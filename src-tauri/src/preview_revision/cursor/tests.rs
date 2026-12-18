use super::*;
use crate::error::AppError;
use crate::readonly_source::test_support::tempdir;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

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

fn page(
    cache: &Mutex<SessionCache>,
    locator: &str,
    offset: usize,
    limit: usize,
    expected: Option<&str>,
) -> AppResult<GuardedPreview<Vec<PreviewEvent>>> {
    read(cache, locator, expected, |entry, query| {
        entry.page(query, offset, limit)
    })
}

fn summaries(events: &[PreviewEvent]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event.text_summary.as_str())
        .collect()
}

fn cached_ends(cache: &Mutex<SessionCache>) -> Vec<usize> {
    cache
        .lock()
        .unwrap()
        .entries
        .back()
        .unwrap()
        .event_ends
        .clone()
}

fn assert_changed<T: std::fmt::Debug>(result: AppResult<GuardedPreview<T>>) {
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("[PREVIEW_SOURCE_CHANGED]"));
}

#[test]
fn composer_cache_reuses_only_matching_records_and_rechecks_missing_bubbles() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    let original = page(&cache, &locator, 0, 2, None)?;
    assert_eq!(summaries(&original.data), ["old question", "old answer"]);
    assert_eq!(cached_ends(&cache), [1, 2]);

    put_composer(
        &writer,
        "bubbleId:another:a",
        json!({"type": 2, "text": "unrelated"}),
    )?;
    let unchanged = page(&cache, &locator, 0, 1, Some(&original.revision))?;
    assert_eq!(summaries(&unchanged.data), ["old question"]);
    // A rebuilt one-event page only knows the end of the first row.
    assert_eq!(cached_ends(&cache), [1, 2]);
    read(
        &cache,
        &locator,
        Some(&original.revision),
        CacheEntry::prompts,
    )?;
    let cached_page = read(
        &cache,
        &locator,
        Some(&original.revision),
        |entry, query| {
            assert!(entry.projected.is_some());
            entry.page(query, 1, 1)
        },
    )?;
    assert_eq!(summaries(&cached_page.data), ["old answer"]);

    writer.execute("DELETE FROM cursorDiskKV WHERE key = 'bubbleId:s:a'", [])?;
    assert_changed(page(&cache, &locator, 0, 1, Some(&original.revision)));
    let missing = page(&cache, &locator, 0, 2, None)?;
    assert_eq!(summaries(&missing.data), ["old question", "missing answer"]);
    let _ = page(&cache, &locator, 0, 1, Some(&missing.revision))?;
    assert_eq!(cached_ends(&cache), [1, 2]);

    put_composer(
        &writer,
        "bubbleId:s:a",
        json!({"type": 2, "text": "restored answer"}),
    )?;
    assert_changed(page(&cache, &locator, 0, 1, Some(&missing.revision)));
    let restored = page(&cache, &locator, 0, 2, None)?;
    assert_eq!(
        summaries(&restored.data),
        ["old question", "restored answer"]
    );
    Ok(())
}

#[test]
fn concurrent_first_readers_reuse_the_same_index() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let _writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> AppResult<()> {
        let read_page = || {
            start.wait();
            read(&cache, &locator, None, |entry, query| {
                let reused = !entry.event_ends.is_empty();
                Ok((reused, entry.page(query, 0, 1)?))
            })
        };
        let first = scope.spawn(read_page);
        let second = scope.spawn(read_page);
        let first = first.join().unwrap()?;
        let second = second.join().unwrap()?;
        assert_eq!(first.revision, second.revision);
        assert_eq!(summaries(&first.data.1), ["old question"]);
        assert_eq!(summaries(&second.data.1), ["old question"]);
        assert_ne!(first.data.0, second.data.0);
        Ok(())
    })
}

#[test]
fn concurrent_wal_commit_cannot_mix_verified_and_reloaded_rows() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    let filler = "x".repeat(INLINE_ROW_BYTES);
    put_composer(
        &writer,
        "bubbleId:s:a",
        json!({"type":2, "text":"old answer", "extra":filler}),
    )?;
    let initial = page(&cache, &locator, 0, 2, None)?;

    writer.execute_batch("BEGIN IMMEDIATE;")?;
    put_composer(
        &writer,
        "bubbleId:s:q",
        json!({"type": 1, "text": "new question"}),
    )?;
    put_composer(
        &writer,
        "bubbleId:s:a",
        json!({"type": 2, "text": "new answer", "extra": filler}),
    )?;
    assert_eq!(
        summaries(&page(&cache, &locator, 0, 1, Some(&initial.revision))?.data),
        ["old question"]
    );

    let in_flight = read(&cache, &locator, Some(&initial.revision), |entry, query| {
        // Commit after all evidence matched, before the page queries its rows.
        writer.execute_batch("COMMIT;")?;
        entry.page(query, 0, 2)
    })?;
    assert_eq!(summaries(&initial.data), ["old question", "old answer"]);
    assert_eq!(summaries(&in_flight.data), ["old question", "old answer"]);
    assert_changed(page(&cache, &locator, 1, 1, Some(&initial.revision)));
    let refreshed = page(&cache, &locator, 0, 2, None)?;
    assert_eq!(summaries(&refreshed.data), ["new question", "new answer"]);
    assert_ne!(refreshed.revision, initial.revision);

    writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    let _ = page(&cache, &locator, 0, 1, Some(&refreshed.revision))?;
    assert_eq!(cached_ends(&cache), [1, 2]);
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
    let old = page(&cache, &locator, 0, 2, None)?;
    std::fs::rename(&path, root.path().join("original.vscdb"))?;
    std::fs::rename(&replacement, &path)?;
    assert_changed(page(&cache, &locator, 0, 1, Some(&old.revision)));
    let new = page(&cache, &locator, 0, 2, None)?;
    assert_eq!(summaries(&new.data), ["old question", "new answer"]);
    Ok(())
}

fn agent_fixture(dir: &Path) -> AppResult<Connection> {
    let writer = Connection::open(cursor_agent_store::store_path(dir))?;
    writer.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);",
    )?;
    Ok(writer)
}

fn put_agent_root(writer: &Connection, root: [u8; 32], children: &[[u8; 32]]) -> AppResult<()> {
    let mut protobuf_root = Vec::new();
    for child in children {
        protobuf_root.extend_from_slice(&[10, 32]);
        protobuf_root.extend_from_slice(child);
    }
    writer.execute(
        "INSERT OR REPLACE INTO blobs VALUES (?1,?2)",
        params![hex::encode(root), protobuf_root],
    )?;
    let header =
        hex::encode(json!({"agentId": "s", "latestRootBlobId": hex::encode(root)}).to_string());
    writer.execute(
        "INSERT OR REPLACE INTO meta VALUES ('header', ?1)",
        [header],
    )?;
    Ok(())
}

fn put_agent_message(writer: &Connection, child: [u8; 32], message: Value) -> AppResult<()> {
    writer.execute(
        "INSERT OR REPLACE INTO blobs VALUES (?1,?2)",
        params![hex::encode(child), serde_json::to_vec(&message)?],
    )?;
    Ok(())
}

#[test]
fn agent_cache_revalidates_wal_blobs_and_the_selected_root() -> AppResult<()> {
    let root = tempdir()?;
    let writer = agent_fixture(root.path())?;
    let locator = cursor_sessions::encode_agent_locator(root.path(), "s")?;
    let cache = Mutex::new(SessionCache::default());
    writer.execute("DROP TABLE blobs", [])?;
    let empty = page(&cache, &locator, 0, 1, None)?;
    assert!(empty.data.is_empty());
    assert!(page(&cache, &locator, 0, 1, Some(&empty.revision))?
        .data
        .is_empty());

    let timeline = read(&cache, &locator, Some(&empty.revision), CacheEntry::prompts)?;
    assert_eq!(timeline.data.total_events, 0);
    assert!(timeline.data.prompts.is_empty());

    writer.execute("CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB)", [])?;
    put_agent_root(&writer, [1; 32], &[[2; 32]])?;
    put_agent_message(&writer, [2; 32], json!({"role":"user","content":"old"}))?;
    let initial = page(&cache, &locator, 0, 1, None)?;
    assert_eq!(summaries(&initial.data), ["old"]);
    let _ = page(&cache, &locator, 0, 0, Some(&initial.revision))?;
    assert_eq!(cached_ends(&cache), [1]);

    put_agent_message(&writer, [2; 32], json!({"role":"user","content":"new"}))?;
    assert_changed(page(&cache, &locator, 0, 1, Some(&initial.revision)));
    let wal_edit = page(&cache, &locator, 0, 1, None)?;
    assert_eq!(summaries(&wal_edit.data), ["new"]);

    // Switch the meta header to another graph while leaving all old rows intact.
    put_agent_root(&writer, [3; 32], &[[4; 32]])?;
    put_agent_message(
        &writer,
        [4; 32],
        json!({"role":"user","content":"new root"}),
    )?;
    assert_changed(page(&cache, &locator, 0, 1, Some(&wal_edit.revision)));
    let switched = page(&cache, &locator, 0, 1, None)?;
    assert_eq!(summaries(&switched.data), ["new root"]);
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

fn assert_pages_match_full_projection(
    cache: &Mutex<SessionCache>,
    locator: &str,
    revision: &str,
) -> AppResult<()> {
    let all = cursor_sessions::load_preview_events_from_locator(locator)?;
    // Read a deep slice before asking for the timeline, then exercise every
    // boundary after the sequence and its zero-event rows are fully indexed.
    let deep = page(cache, locator, 4, 2, Some(revision))?;
    assert_eq!(
        serde_json::to_value(deep.data)?,
        serde_json::to_value(&all[4..6])?
    );
    let timeline = read(cache, locator, Some(revision), CacheEntry::prompts)?.data;
    assert_eq!(timeline.total_events, all.len());
    assert_eq!(
        serde_json::to_value(timeline)?,
        serde_json::to_value(cursor_sessions::preview_user_prompts(locator)?)?
    );
    for offset in 0..=all.len() {
        let page = page(cache, locator, offset, 2, Some(revision))?;
        let expected_end = (offset + 2).min(all.len());
        assert_eq!(
            serde_json::to_value(&page.data)?,
            serde_json::to_value(&all[offset..expected_end])?
        );
    }
    Ok(())
}

#[test]
fn composer_large_tool_rows_are_verified_outside_the_page_and_split_precisely() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    put_composer(
        &writer,
        "composerData:s",
        json!({"fullConversationHeadersOnly":[
            {"bubbleId":"q","type":1}, {"bubbleId":"empty","type":2}, {"bubbleId":"tool","type":2},
            {"bubbleId":"missing","type":2,"grouping":{"textPreview":"fallback"}},
            {"bubbleId":"broken","type":2}, {"bubbleId":"a","type":2}, {"bubbleId":"tool","type":2}
        ]}),
    )?;
    put_composer(&writer, "bubbleId:s:empty", Value::Null)?;
    writer.execute(
        "INSERT INTO cursorDiskKV VALUES ('bubbleId:s:broken', x'FF')",
        [],
    )?;
    let tool = |last: char| {
        json!({"type":2,"text":"before tool","thinking":{"text":"thought"},
            "toolFormerData":{"toolCallId":"one","name":"Read","result":format!("{}{last}", "x".repeat(INLINE_ROW_BYTES))}
        })
    };
    put_composer(&writer, "bubbleId:s:tool", tool('a'))?;
    let first = page(&cache, &locator, 0, 1, None)?;
    assert_eq!(cached_ends(&cache), [1]);
    {
        let guard = cache.lock().unwrap();
        let entry = guard.entries.back().unwrap();
        assert_eq!(entry.messages.len(), 7);
        assert!(matches!(entry.messages[2].record.proof, Proof::Digest(_)));
        assert!(matches!(entry.messages[3].record.proof, Proof::Missing));
    }
    assert_pages_match_full_projection(&cache, &locator, &first.revision)?;
    assert!(cache
        .lock()
        .unwrap()
        .entries
        .back()
        .unwrap()
        .projected
        .is_none());

    let before = cursor_sessions::preview_range(&locator, 0, 1)?;
    put_composer(&writer, "bubbleId:s:tool", tool('b'))?;
    assert_changed(page(&cache, &locator, 0, 1, Some(&first.revision)));
    assert_changed(read(
        &cache,
        &locator,
        Some(&first.revision),
        CacheEntry::prompts,
    ));
    let refreshed = page(&cache, &locator, 0, 1, None)?;
    assert_eq!(
        serde_json::to_value(refreshed.data)?,
        serde_json::to_value(before)?
    );
    assert_eq!(cached_ends(&cache), [1]);
    Ok(())
}

#[test]
fn agent_pages_skip_empty_rows_and_revalidate_large_off_page_blobs() -> AppResult<()> {
    let root = tempdir()?;
    let writer = agent_fixture(root.path())?;
    let locator = cursor_sessions::encode_agent_locator(root.path(), "s")?;
    let cache = Mutex::new(SessionCache::default());
    put_agent_root(
        &writer,
        [1; 32],
        &[[2; 32], [3; 32], [4; 32], [5; 32], [6; 32], [7; 32]],
    )?;
    put_agent_message(
        &writer,
        [2; 32],
        json!({"role":"user", "content":"question"}),
    )?;
    writer.execute(
        "INSERT INTO blobs VALUES (?1,x'7B')",
        [hex::encode([4; 32])],
    )?;
    put_agent_message(
        &writer,
        [5; 32],
        json!({"role":"assistant","content":[
            {"type":"text","text":"before"}, {"type":"tool-call","toolName":"Read","toolCallId":"one"},
            {"type":"text","text":"after"}
        ]}),
    )?;
    let result = |last: char| {
        json!({"role":"tool","content":[
            {"type":"tool-result","toolCallId":"one","result":format!("{}{last}", "x".repeat(INLINE_ROW_BYTES))}
        ]})
    };
    put_agent_message(&writer, [6; 32], result('a'))?;
    put_agent_message(
        &writer,
        [7; 32],
        json!({"role":"assistant", "content":"done"}),
    )?;
    let first = page(&cache, &locator, 0, 1, None)?;
    assert_eq!(cached_ends(&cache), [1]);
    assert_pages_match_full_projection(&cache, &locator, &first.revision)?;
    assert!(cache
        .lock()
        .unwrap()
        .entries
        .back()
        .unwrap()
        .projected
        .is_none());

    put_agent_message(&writer, [6; 32], result('b'))?;
    assert_changed(page(&cache, &locator, 1, 1, Some(&first.revision)));
    // Strict BLOB typing must still fail for a row beyond the selected page.
    writer.execute(
        "UPDATE blobs SET data = CAST(data AS TEXT) WHERE id = ?1",
        [hex::encode([6; 32])],
    )?;
    assert!(matches!(
        page(&cache, &locator, 0, 1, None),
        Err(AppError::Sqlite(rusqlite::Error::InvalidColumnType(..)))
    ));
    Ok(())
}

#[test]
fn cache_evicts_by_size_and_recency_without_discarding_small_entries_for_an_oversized_one() {
    let mut cache = SessionCache::default();
    let entry = |name: &str, bytes| CacheEntry {
        locator: name.to_owned(),
        store: Store::Composer,
        anchor: Record {
            key: String::new(),
            proof: Proof::Missing,
        },
        messages: Vec::new(),
        revision: name.to_owned(),
        input_bytes: bytes,
        event_ends: Vec::new(),
        timeline: None,
        projected: None,
    };
    cache.insert(entry("first", 1));
    cache.insert(entry("second", 1));
    let first = cache.take("first").unwrap();
    cache.insert(first);
    cache.insert(entry("large", CACHE_BYTES - 1));
    assert!(cache.take("second").is_none());
    cache.insert(entry("oversized", CACHE_BYTES + 1));
    assert!(cache.take("oversized").is_none());
    assert!(cache.take("first").is_some());
    for index in 0..CACHE_SESSIONS + 1 {
        cache.insert(entry(&index.to_string(), 1));
    }
    assert_eq!(cache.entries.len(), CACHE_SESSIONS);
    assert!(cache.take("0").is_none());

    let mut evidence = Evidence::new("locator");
    evidence.inline_bytes = INLINE_SESSION_BYTES - 1;
    assert!(matches!(
        evidence.record("fits", Some(b"x"), INLINE_ROW_BYTES),
        Proof::Bytes(_)
    ));
    assert!(matches!(
        evidence.record("oversized", Some(b"x"), INLINE_ROW_BYTES),
        Proof::Digest(_)
    ));
}

#[test]
fn packed_tool_output_checks_every_byte_before_reusing_a_page() -> AppResult<()> {
    let root = tempdir()?;
    let path = root.path().join("state.vscdb");
    let writer = composer_fixture(&path)?;
    let locator = cursor_sessions::encode_composer_locator(&path, "s")?;
    let cache = Mutex::new(SessionCache::default());
    let output = |suffix: char| {
        json!({"type":2,"toolFormerData":{
            "name":"Read","result":format!("{}{suffix}", "terminal output ".repeat(5120))
        }})
    };
    put_composer(&writer, "bubbleId:s:a", output('a'))?;
    let first = page(&cache, &locator, 0, 1, None)?;
    let timeline = read(&cache, &locator, Some(&first.revision), CacheEntry::prompts)?;
    assert_eq!(timeline.data.total_events, 3);
    {
        let guard = cache.lock().unwrap();
        let entry = guard.entries.back().unwrap();
        assert!(matches!(entry.messages[1].record.proof, Proof::Packed(_)));
        assert!(entry.projected.is_none());
    }
    let result = page(&cache, &locator, 2, 1, Some(&first.revision))?;
    assert_eq!(result.data[0].role, "tool_result");
    assert!(result.data[0].raw["message"]["content"][0]["content"]
        .as_str()
        .unwrap()
        .ends_with('a'));
    put_composer(&writer, "bubbleId:s:a", output('b'))?;
    assert_changed(page(&cache, &locator, 0, 1, Some(&first.revision)));
    assert_changed(read(
        &cache,
        &locator,
        Some(&first.revision),
        CacheEntry::prompts,
    ));
    Ok(())
}

#[test]
fn compression_budget_and_corruption_cannot_change_or_bypass_revision_checks() {
    let data = vec![42; MIN_PACKED_BYTES];
    let mut packed = Evidence::new("same");
    let proof = packed.record("key", Some(&data), INLINE_ROW_BYTES);
    assert!(matches!(proof, Proof::Packed(_)));
    assert_eq!(packed.packed_bytes, proof.allocated_bytes());
    let mut fallback = Evidence::new("same");
    fallback.packed_bytes = PACKED_SESSION_BYTES - 1;
    assert!(matches!(
        fallback.record("key", Some(&data), INLINE_ROW_BYTES),
        Proof::Digest(_)
    ));
    assert_eq!(packed.finish(), fallback.finish());
    let mut buffer = VerificationBuffer::default();
    assert!(proof.matches(Some(&data), &mut buffer));
    let mut changed = data.clone();
    changed.push(42);
    assert!(!proof.matches(Some(&changed), &mut buffer));
    assert!(!proof.matches(None, &mut buffer));
    let damaged = Proof::Packed(vec![0; 10].into_boxed_slice());
    assert!(!damaged.matches(Some(&data), &mut buffer));
    assert!(proof.matches(Some(&data), &mut buffer));
}

#[test]
fn incompressible_and_oversized_inputs_keep_full_digest_validation() {
    let mut evidence = Evidence::new("fallback");
    let random: Vec<u8> = (0..512u32)
        .flat_map(|n| Sha256::digest(n.to_le_bytes()))
        .collect();
    for mut bytes in [random, vec![0; MAX_PACKED_BYTES + 1]] {
        let proof = evidence.record("key", Some(&bytes), INLINE_ROW_BYTES);
        assert!(matches!(proof, Proof::Digest(_)));
        let mut buffer = VerificationBuffer::default();
        assert!(proof.matches(Some(&bytes), &mut buffer));
        *bytes.last_mut().unwrap() ^= 1;
        assert!(!proof.matches(Some(&bytes), &mut buffer));
    }
    assert_eq!(evidence.packed_bytes, 0);
}
