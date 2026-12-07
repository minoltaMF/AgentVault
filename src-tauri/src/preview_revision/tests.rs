use super::*;
use crate::readonly_source::test_support::tempdir;
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;

fn transcript(text: &str) -> String {
    format!(
        "{}\n{}\n",
        json!({"type":"user","message":{"role":"user","content":text}}),
        json!({"type":"assistant","message":{"role":"assistant","content":"answer"}})
    )
}

fn page(path: &Path, expected: Option<String>) -> AppResult<GuardedPreview<Vec<PreviewEvent>>> {
    range(
        Some("claude".into()),
        path.to_string_lossy().into(),
        0,
        1,
        expected,
    )
}

fn changed<T: std::fmt::Debug>(result: AppResult<T>) {
    assert!(result
        .unwrap_err()
        .to_string()
        .starts_with("[PREVIEW_SOURCE_CHANGED]"));
}

#[test]
fn pages_and_timeline_share_revision_and_preserve_old_projection() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("source.jsonl");
    fs::write(&path, format!("\nnot-json\n{}", transcript("question")))?;
    for provider in ["claude", "codex"] {
        let provider = Some(provider.to_string());
        let path = path.to_string_lossy().into_owned();
        let first = range(provider.clone(), path.clone(), 0, 1, None)?;
        for (offset, limit) in [(0, 0), (0, 1), (1, 200), (2, 200), (usize::MAX, usize::MAX)] {
            let guarded = range(
                provider.clone(),
                path.clone(),
                offset,
                limit,
                Some(first.revision.clone()),
            )?;
            let old = crate::rollout::preview_session_range(
                provider.clone(),
                path.clone(),
                offset,
                limit,
            )?;
            assert_eq!(
                serde_json::to_value(guarded.data)?,
                serde_json::to_value(old)?
            );
        }
        let timeline = prompts(provider.clone(), path.clone(), Some(first.revision.clone()))?;
        assert_eq!(timeline.revision, first.revision);
        assert_eq!(
            serde_json::to_value(timeline.data)?,
            serde_json::to_value(crate::rollout::preview_session_user_prompts(
                provider, path
            )?)?
        );
    }
    Ok(())
}

#[test]
fn append_truncate_same_size_rewrite_and_identity_replacement_require_refresh() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("source.jsonl");
    fs::write(&path, transcript("old"))?;
    let first = page(&path, None)?;
    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(transcript("append").as_bytes())?;
    changed(page(&path, Some(first.revision)));
    let appended = page(&path, None)?;
    fs::write(&path, transcript("old"))?;
    changed(page(&path, Some(appended.revision)));
    let original = page(&path, None)?;
    let stamp = fs::metadata(&path)?.modified()?;
    fs::write(&path, transcript("new"))?;
    File::options()
        .write(true)
        .open(&path)?
        .set_modified(stamp)?;
    changed(page(&path, Some(original.revision)));
    let rewritten = page(&path, None)?;
    let bytes = fs::read(&path)?;
    fs::rename(&path, temp.path().join("retired.jsonl"))?;
    fs::write(&path, &bytes)?;
    changed(page(&path, Some(rewritten.revision)));
    assert_eq!(page(&path, None)?.data[0].text_summary, "new");
    assert_eq!(fs::read(&path)?, bytes);
    Ok(())
}

#[test]
fn changes_during_read_discard_success_and_parse_errors() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("source.jsonl");
    fs::write(&path, transcript("old"))?;
    changed(file_read("claude", path.to_str().unwrap(), None, || {
        fs::write(&path, transcript("new"))?;
        Ok("stale result")
    }));
    changed(file_read::<()>(
        "claude",
        path.to_str().unwrap(),
        None,
        || {
            fs::write(&path, transcript("old"))?;
            Err(AppError::Other("transient parser error".into()))
        },
    ));
    Ok(())
}

#[test]
fn concurrent_initial_readers_issue_the_same_revision() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("source.jsonl");
    fs::write(&path, transcript("old"))?;
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let readers = (0..8)
        .map(|_| {
            let (path, barrier) = (path.clone(), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                page(&path, None).unwrap().revision
            })
        })
        .collect::<Vec<_>>();
    let revisions = readers
        .into_iter()
        .map(|reader| reader.join().unwrap())
        .collect::<Vec<_>>();
    assert!(revisions.iter().all(|revision| revision == &revisions[0]));
    Ok(())
}

#[test]
fn missing_and_malformed_sources_keep_explicit_error_classes() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("source.jsonl");
    assert!(page(&path, None)
        .unwrap_err()
        .to_string()
        .starts_with("[PREVIEW_FILE_UNAVAILABLE]"));
    fs::write(&path, "not json\n")?;
    assert!(page(&path, None)
        .unwrap_err()
        .to_string()
        .starts_with("[PREVIEW_READ_FAILED]"));
    fs::write(&path, "")?;
    assert!(page(&path, None)?.data.is_empty());
    Ok(())
}

#[test]
fn cline_companion_only_change_invalidates_pages_and_timeline() -> AppResult<()> {
    let temp = tempdir()?;
    let dir = temp.path().join("sessions/cline-cli-tool");
    fs::create_dir_all(&dir)?;
    let path = dir.join("cline-cli-tool.json");
    let companion = dir.join("cline-cli-tool.messages.json");
    fs::write(
        &path,
        include_str!("../../tests/fixtures/cline/cli_tool/cline-cli-tool.json"),
    )?;
    fs::write(
        &companion,
        include_str!("../../tests/fixtures/cline/cli_tool/cline-cli-tool.messages.json"),
    )?;
    crate::cline_sessions::parse_session(temp.path(), &path, None)?;
    let original_manifest = fs::read(&path)?;
    let path = path.to_string_lossy().into_owned();
    let first = range(Some("cline".into()), path.clone(), 0, 2, None)?;
    let mut content: serde_json::Value = serde_json::from_slice(&fs::read(&companion)?)?;
    content["messages"][0]["content"][0]["text"] = "changed body".into();
    fs::write(&companion, content.to_string())?;
    changed(range(
        Some("cline".into()),
        path.clone(),
        2,
        2,
        Some(first.revision.clone()),
    ));
    changed(prompts(
        Some("cline".into()),
        path.clone(),
        Some(first.revision),
    ));
    assert_eq!(fs::read(path)?, original_manifest);
    Ok(())
}

#[test]
fn dsh_new_generation_invalidates_even_unchanged_old_file() -> AppResult<()> {
    let temp = tempdir()?;
    let dir = temp.path().join("sessions/project/session");
    fs::create_dir_all(&dir)?;
    let path = dir.join("session.v4.jsonl");
    fs::write(
        &path,
        include_str!("../../tests/fixtures/dsh/sample-v4.jsonl"),
    )?;
    crate::dsh_sessions::parse_session(temp.path(), &path, None)?;
    let first = range(
        Some("dsh".into()),
        path.to_string_lossy().into(),
        0,
        2,
        None,
    )?;
    changed(file_read(
        "dsh",
        path.to_str().unwrap(),
        Some(&first.revision),
        || {
            fs::write(dir.join("session.v5.jsonl"), "new generation")?;
            Ok(())
        },
    ));
    changed(range(
        Some("dsh".into()),
        path.to_string_lossy().into(),
        2,
        2,
        Some(first.revision),
    ));
    Ok(())
}

#[test]
fn hermes_wal_change_invalidates_but_unrelated_session_does_not() -> AppResult<()> {
    let temp = tempdir()?;
    let db = rusqlite::Connection::open(temp.path().join("state.db"))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE messages(id INTEGER,session_id TEXT,role TEXT,content TEXT,timestamp REAL); INSERT INTO messages VALUES(1,'s','user','old',1);")?;
    crate::readonly_source::register("hermes", temp.path());
    let path = crate::readonly_source::locator("hermes", temp.path(), "s");
    let first = range(Some("hermes".into()), path.clone(), 0, 1, None)?;
    assert_eq!(
        prompts(
            Some("hermes".into()),
            path.clone(),
            Some(first.revision.clone())
        )?
        .revision,
        first.revision
    );
    db.execute(
        "INSERT INTO messages VALUES(2,'other','user','unrelated',2)",
        [],
    )?;
    range(
        Some("hermes".into()),
        path.clone(),
        0,
        1,
        Some(first.revision.clone()),
    )?;
    db.execute("UPDATE messages SET content='new' WHERE session_id='s'", [])?;
    changed(prompts(
        Some("hermes".into()),
        path.clone(),
        Some(first.revision),
    ));
    assert_eq!(
        range(Some("hermes".into()), path, 0, 1, None)?.data[0].text_summary,
        "new"
    );
    assert!(temp.path().join("state.db-wal").metadata()?.len() > 32);
    Ok(())
}

#[test]
fn cache_bound_counts_allocated_capacity_and_limits_entries() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("source.jsonl");
    fs::write(&path, "")?;
    let mut entries = VecDeque::new();
    for index in 0..4 {
        let mut bytes = Vec::with_capacity(1024);
        bytes.push(0);
        entries.push_back(Arc::new(FileState {
            path: path.clone(),
            identity: Handle::from_path(&path)?,
            token: index.to_string(),
            content: Arc::new(FileContent {
                digest: String::new(),
                bytes: Some(bytes),
            }),
        }));
    }
    trim_cache(&mut entries, 3, 2048);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries.front().unwrap().token, "2");
    trim_cache(&mut entries, 1, 2048);
    assert_eq!(entries.len(), 1);
    trim_cache(&mut entries, 1, 512);
    assert!(entries.is_empty());
    Ok(())
}

#[test]
fn zcode_wal_part_change_invalidates_and_retains_projection() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("cli/db/db.sqlite");
    fs::create_dir_all(path.parent().unwrap())?;
    let db = rusqlite::Connection::open(&path)?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE message(id TEXT,session_id TEXT,data TEXT,time_created INTEGER); CREATE TABLE part(id TEXT,message_id TEXT,session_id TEXT,data TEXT,time_created INTEGER);")?;
    db.execute(
        "INSERT INTO message VALUES('m','s',?1,1)",
        [json!({"role":"user"}).to_string()],
    )?;
    db.execute(
        "INSERT INTO part VALUES('p','m','s',?1,1)",
        [json!({"type":"text","text":"old"}).to_string()],
    )?;
    crate::readonly_source::register("zcode", temp.path());
    let locator = crate::readonly_source::locator("zcode", temp.path(), "s");
    let first = range(Some("zcode".into()), locator.clone(), 0, 20, None)?;
    assert_eq!(
        serde_json::to_value(&first.data)?,
        serde_json::to_value(crate::zcode_sessions::preview_range(&locator, 0, 20)?)?
    );
    let timeline = prompts(
        Some("zcode".into()),
        locator.clone(),
        Some(first.revision.clone()),
    )?;
    assert_eq!(
        serde_json::to_value(timeline.data)?,
        serde_json::to_value(crate::rollout::preview_session_user_prompts(
            Some("zcode".into()),
            locator.clone()
        )?)?
    );
    db.execute(
        "UPDATE part SET data=?1",
        [json!({"type":"text","text":"new"}).to_string()],
    )?;
    changed(range(
        Some("zcode".into()),
        locator,
        0,
        20,
        Some(first.revision),
    ));
    assert!(temp.path().join("cli/db/db.sqlite-wal").metadata()?.len() > 32);
    Ok(())
}

#[cfg(unix)]
#[test]
fn guarded_read_rejects_source_and_database_sidecar_links() -> AppResult<()> {
    use std::os::unix::fs::symlink;
    let temp = tempdir()?;
    let source = temp.path().join("source.jsonl");
    let alias = temp.path().join("alias.jsonl");
    fs::write(&source, transcript("body"))?;
    symlink(&source, &alias)?;
    assert!(page(&alias, None).is_err());
    let db = temp.path().join("state.db");
    drop(rusqlite::Connection::open(&db)?);
    symlink(&source, temp.path().join("state.db-wal"))?;
    assert!(open_database(&db).is_err());
    Ok(())
}

#[test]
fn oversized_source_uses_streaming_digest_without_cached_bytes() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("large.bin");
    File::create(&path)?.set_len(CACHE_BYTES as u64 + 1)?;
    let state = file_state(&path)?;
    assert!(state.content.bytes.is_none());
    let again = file_state(&path)?;
    assert_eq!(state.token, again.token);
    assert_eq!(state.content.digest, again.content.digest);
    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b"x")?;
    assert_ne!(state.content.digest, file_state(&path)?.content.digest);
    Ok(())
}

#[test]
fn same_length_change_after_the_first_comparison_chunk_refreshes_content() -> AppResult<()> {
    let temp = tempdir()?;
    let path = temp.path().join("multi-chunk.bin");
    let mut bytes = vec![b'a'; 100_000];
    fs::write(&path, &bytes)?;
    let first = file_state(&path)?;
    assert!(Arc::ptr_eq(&first.content, &file_state(&path)?.content));
    bytes[98_000] = b'b';
    fs::write(&path, &bytes)?;
    let changed = file_state(&path)?;
    assert_ne!(changed.content.digest, first.content.digest);
    assert_eq!(changed.content.bytes.as_deref(), Some(bytes.as_slice()));
    assert!(Arc::ptr_eq(&changed.content, &file_state(&path)?.content));
    Ok(())
}
