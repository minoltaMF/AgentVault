use super::*;
use crate::readonly_source::test_support::tempdir;
use rusqlite::params;
use serde_json::json;

fn composer_fixture(path: &Path) -> AppResult<Connection> {
    let writer = Connection::open(path)?;
    writer.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, lastUpdatedAt INTEGER);
         CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);",
    )?;
    put_composer(
        &writer,
        "composerData:s",
        json!({
            "fullConversationHeadersOnly": [
                {"bubbleId": "q", "type": 1},
                {"bubbleId": "a", "type": 2, "grouping": {"textPreview": "missing answer"}}
            ]
        }),
    )?;
    put_composer(
        &writer,
        "bubbleId:s:q",
        json!({"type": 1, "text": "old question"}),
    )?;
    put_composer(
        &writer,
        "bubbleId:s:a",
        json!({"type": 2, "text": "old answer"}),
    )?;
    Ok(writer)
}

fn put_composer(db: &Connection, key: &str, value: Value) -> AppResult<()> {
    db.execute(
        "INSERT OR REPLACE INTO cursorDiskKV VALUES (?1,?2)",
        params![key, value.to_string()],
    )?;
    Ok(())
}

fn summaries(snapshot: &Snapshot) -> Vec<&str> {
    snapshot
        .events
        .iter()
        .map(|event| event.text_summary.as_str())
        .collect()
}

#[test]
fn composer_cache_reuses_only_matching_records_and_rechecks_missing_bubbles() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    let original = snapshot(&cache, &locator)?;
    assert_eq!(summaries(&original), ["old question", "old answer"]);
    assert!(Arc::ptr_eq(&original, &snapshot(&cache, &locator)?));

    // A commit touching a different session does not require parsing this one.
    put_composer(
        &writer,
        "bubbleId:another:a",
        json!({"type": 2, "text": "unrelated"}),
    )?;
    assert!(Arc::ptr_eq(&original, &snapshot(&cache, &locator)?));

    writer.execute("DELETE FROM cursorDiskKV WHERE key = 'bubbleId:s:a'", [])?;
    let missing = snapshot(&cache, &locator)?;
    assert_eq!(summaries(&missing), ["old question", "missing answer"]);
    assert_ne!(missing.revision, original.revision);
    assert!(Arc::ptr_eq(&missing, &snapshot(&cache, &locator)?));

    put_composer(
        &writer,
        "bubbleId:s:a",
        json!({"type": 2, "text": "restored answer"}),
    )?;
    let restored = snapshot(&cache, &locator)?;
    assert_eq!(summaries(&restored), ["old question", "restored answer"]);
    assert_ne!(restored.revision, missing.revision);
    Ok(())
}

#[test]
fn concurrent_first_readers_reuse_the_same_snapshot() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let _writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> AppResult<()> {
        let read = || {
            start.wait();
            snapshot(&cache, &locator)
        };
        let first = scope.spawn(read);
        let second = scope.spawn(read);
        let first = first.join().unwrap()?;
        let second = second.join().unwrap()?;
        assert!(Arc::ptr_eq(&first, &second));
        Ok(())
    })
}

#[test]
fn concurrent_wal_commit_cannot_mix_verified_and_reloaded_rows() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let _writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    let initial = snapshot(&cache, &locator)?;
    let entry = cache.lock().unwrap().get(&locator).unwrap();

    let reader = open_database(&path)?;
    // Establish the reader snapshot before a different connection commits both edits.
    reader.query_row(
        cursor_sessions::PREVIEW_VALUE_SQL,
        ["composerData:s"],
        |row| row.get::<_, String>(0),
    )?;
    let writer = Connection::open(&path)?;
    writer.execute_batch("BEGIN IMMEDIATE;")?;
    put_composer(
        &writer,
        "bubbleId:s:q",
        json!({"type": 1, "text": "new question"}),
    )?;
    put_composer(
        &writer,
        "bubbleId:s:a",
        json!({"type": 2, "text": "new answer"}),
    )?;
    assert!(entry.matches(&reader, &Store::Composer)?);
    assert!(Arc::ptr_eq(&initial, &snapshot(&cache, &locator)?));
    writer.execute_batch("COMMIT;")?;
    assert!(entry.matches(&reader, &Store::Composer)?);
    drop(reader);

    let refreshed = snapshot(&cache, &locator)?;
    assert_eq!(summaries(&initial), ["old question", "old answer"]);
    assert_eq!(summaries(&refreshed), ["new question", "new answer"]);
    assert_ne!(refreshed.revision, initial.revision);
    assert!(expect_revision(&refreshed.revision, Some(&initial.revision)).is_err());

    writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    assert!(Arc::ptr_eq(&refreshed, &snapshot(&cache, &locator)?));
    Ok(())
}

#[test]
fn replacement_database_is_read_again_after_the_old_handle_is_closed() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    drop(composer_fixture(&path)?);
    let replacement = root.path().join("replacement.vscdb");
    let writer = composer_fixture(&replacement)?;
    put_composer(
        &writer,
        "bubbleId:s:a",
        json!({"type": 2, "text": "new answer"}),
    )?;
    drop(writer);
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    let old = snapshot(&cache, &locator)?;
    std::fs::rename(&path, root.path().join("original.vscdb"))?;
    std::fs::rename(&replacement, &path)?;
    let new = snapshot(&cache, &locator)?;
    assert_eq!(summaries(&new), ["old question", "new answer"]);
    assert_ne!(old.revision, new.revision);
    Ok(())
}

fn put_agent_graph(
    writer: &Connection,
    root: [u8; 32],
    child: [u8; 32],
    text: &str,
) -> AppResult<()> {
    let mut protobuf_root = vec![10, 32];
    protobuf_root.extend_from_slice(&child);
    writer.execute(
        "INSERT OR REPLACE INTO blobs VALUES (?1,?2)",
        params![hex::encode(root), protobuf_root],
    )?;
    writer.execute(
        "INSERT OR REPLACE INTO blobs VALUES (?1,?2)",
        params![
            hex::encode(child),
            serde_json::to_vec(&json!({"role": "user", "content": text}))?
        ],
    )?;
    let header =
        hex::encode(json!({"agentId": "s", "latestRootBlobId": hex::encode(root)}).to_string());
    writer.execute(
        "INSERT OR REPLACE INTO meta VALUES ('header', ?1)",
        [header],
    )?;
    Ok(())
}

#[test]
fn agent_cache_revalidates_wal_blobs_and_the_selected_root() -> AppResult<()> {
    let root = tempdir()?;
    let path = cursor_agent_store::store_path(root.path());
    let writer = Connection::open(path)?;
    writer.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);",
    )?;
    let locator = cursor_sessions::encode_agent_locator(root.path(), "s")?;
    let cache = Mutex::new(SessionCache::default());
    let empty = snapshot(&cache, &locator)?;
    assert!(empty.events.is_empty());
    assert!(Arc::ptr_eq(&empty, &snapshot(&cache, &locator)?));

    put_agent_graph(&writer, [1; 32], [2; 32], "old")?;
    let initial = snapshot(&cache, &locator)?;
    assert_eq!(summaries(&initial), ["old"]);
    assert!(Arc::ptr_eq(&initial, &snapshot(&cache, &locator)?));
    put_agent_graph(&writer, [1; 32], [2; 32], "new")?;
    let wal_edit = snapshot(&cache, &locator)?;
    assert_eq!(summaries(&wal_edit), ["new"]);
    assert_ne!(wal_edit.revision, initial.revision);

    // Switch the meta header to another graph while leaving all old rows intact.
    put_agent_graph(&writer, [3; 32], [4; 32], "new root")?;
    let switched = snapshot(&cache, &locator)?;
    assert_eq!(summaries(&switched), ["new root"]);
    assert_ne!(switched.revision, wal_edit.revision);
    Ok(())
}

#[test]
fn cursor_page_and_timeline_share_revision_and_match_uncached_projection() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let _writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let baseline = cursor_sessions::preview_user_prompts(&locator)?;
    let first = super::super::range(Some("cursor".into()), locator.clone(), 0, 1, None)?;
    let expected = Some(first.revision);
    let timeline = super::super::prompts(Some("cursor".into()), locator.clone(), expected.clone())?;
    let second = super::super::range(
        Some("cursor".into()),
        locator.clone(),
        1,
        1,
        expected.clone(),
    )?;
    assert_eq!(
        serde_json::to_value(timeline.data)?,
        serde_json::to_value(baseline)?
    );
    assert_eq!(second.revision, timeline.revision);
    assert_eq!(second.data[0].text_summary, "old answer");
    assert!(super::super::range(
        Some("cursor".into()),
        locator,
        usize::MAX,
        usize::MAX,
        expected
    )?
    .data
    .is_empty());
    Ok(())
}

#[test]
fn cache_evicts_by_size_and_recency_and_discards_oversized_evidence() {
    let mut cache = SessionCache::default();
    let entry = |name: &str, bytes| CacheEntry {
        locator: name.to_owned(),
        store: Store::Composer,
        rows: Vec::new(),
        snapshot: Arc::new(Snapshot {
            revision: name.to_owned(),
            events: Vec::new(),
        }),
        bytes,
    };
    cache.insert(entry("first", 1));
    cache.insert(entry("second", 1));
    cache.get("first").unwrap();
    cache.insert(entry("large", CACHE_BYTES - 1));
    assert!(cache.get("second").is_none());
    assert!(cache.get("first").is_some());
    for index in 0..CACHE_SESSIONS + 1 {
        cache.insert(entry(&index.to_string(), 1));
    }
    assert_eq!(cache.entries.len(), CACHE_SESSIONS);
    assert!(cache.get("0").is_none());

    let mut recorded = RowRecorder {
        rows: Some(Vec::new()),
        bytes: CACHE_BYTES,
    };
    recorded.record("one more key".to_owned(), None);
    assert!(recorded.rows.is_none());
}
