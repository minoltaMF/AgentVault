use super::*;
use std::fs::{self, FileTimes, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);
impl Fixture {
    fn new(text: impl AsRef<[u8]>) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "agentvault-claude-cursor-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let result = Self(root.join("synthetic.jsonl"));
        fs::write(&result.0, text).unwrap();
        result
    }
    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        AFTER_READ.with(|hook| *hook.borrow_mut() = None);
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn read_page(
    fixture: &Fixture,
    offset: usize,
    limit: usize,
    cache: &Mutex<Cache>,
) -> Vec<PreviewEvent> {
    let expected = super::super::preview_range_uncached(fixture.path(), offset, limit).unwrap();
    let actual = read_with_cache(fixture.path(), offset, limit, cache).unwrap();
    assert_eq!(
        serde_json::to_value(&actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    actual
}

#[test]
fn warm_page_skips_json_parsing_but_keeps_physical_indices() {
    let fixture = Fixture::new("\n{bad\r\nnull\r\n{\"isMeta\":true}\ntrue\n\"tail\"");
    let cache = Mutex::new(Cache::default());
    assert_eq!(read_page(&fixture, 0, 2, &cache)[1].index, 3);
    PARSED.with(|count| count.set(0));
    assert_eq!(read_page(&fixture, 2, 2, &cache)[0].index, 4);
    assert_eq!(PARSED.with(|count| count.get()), 2);
    PARSED.with(|count| count.set(0));
    read_page(&fixture, 2, 2, &cache);
    assert_eq!(
        PARSED.with(|count| count.get()),
        2,
        "repeat-page start is cached too"
    );
    read_page(&fixture, 0, 1, &cache);
    read_page(&fixture, 99, 200, &cache);
    read_page(&fixture, usize::MAX, usize::MAX, &cache);
}

#[test]
fn append_truncate_and_unterminated_tail_invalidate_and_recount() {
    let fixture = Fixture::new("null\n{\"message\":");
    let cache = Mutex::new(Cache::default());
    read_page(&fixture, 0, 200, &cache);
    OpenOptions::new()
        .append(true)
        .open(&fixture.0)
        .unwrap()
        .write_all(b"null}\ntrue\n")
        .unwrap();
    PARSED.with(|count| count.set(0));
    let page = read_page(&fixture, 1, 2, &cache);
    assert_eq!(page[0].index, 1);
    assert_eq!(PARSED.with(|count| count.get()), 3);
    fs::write(&fixture.0, b"false\n").unwrap();
    assert!(read_page(&fixture, 1, 1, &cache).is_empty());
    assert_eq!(read_page(&fixture, 0, 1, &cache)[0].raw, Value::Bool(false));
}

#[test]
fn same_length_timestamp_rewrite_requires_prefix_bytes() {
    let fixture = Fixture::new("null\ntrue\nfalse\n");
    let cache = Mutex::new(Cache::default());
    read_page(&fixture, 0, 2, &cache);
    let modified = fs::metadata(&fixture.0).unwrap().modified().unwrap();
    // Same byte length, but one old event becomes a malformed line: offsets move.
    fs::write(&fixture.0, b"bad!\ntrue\nfalse\n").unwrap();
    File::options()
        .write(true)
        .open(&fixture.0)
        .unwrap()
        .set_times(FileTimes::new().set_modified(modified))
        .unwrap();
    PARSED.with(|count| count.set(0));
    assert!(read_page(&fixture, 2, 1, &cache).is_empty());
    assert_eq!(PARSED.with(|count| count.get()), 3);
}

#[test]
fn replacement_with_same_bytes_and_stamp_invalidates_identity() {
    let fixture = Fixture::new("null\ntrue\nfalse\n");
    let cache = Mutex::new(Cache::default());
    read_page(&fixture, 0, 2, &cache);
    let modified = fs::metadata(&fixture.0).unwrap().modified().unwrap();
    let replacement = fixture.0.with_extension("replacement");
    fs::write(&replacement, b"null\ntrue\nfalse\n").unwrap();
    File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_times(FileTimes::new().set_modified(modified))
        .unwrap();
    fs::remove_file(&fixture.0).unwrap();
    fs::rename(replacement, &fixture.0).unwrap();
    PARSED.with(|count| count.set(0));
    read_page(&fixture, 2, 1, &cache);
    assert_eq!(PARSED.with(|count| count.get()), 3);
}

#[test]
fn changed_cached_prefix_does_not_hide_invalid_utf8_or_all_bad_json() {
    let fixture = Fixture::new("null\ntrue\n");
    let cache = Mutex::new(Cache::default());
    read_page(&fixture, 0, 1, &cache);
    fs::write(&fixture.0, b"\xff\ntrue\n").unwrap();
    assert!(matches!(
        read_with_cache(fixture.path(), 1, 1, &cache),
        Err(AppError::Io(_))
    ));
    fs::write(&fixture.0, b"broken\n").unwrap();
    assert!(matches!(
        read_with_cache(fixture.path(), 99, 1, &cache),
        Err(AppError::Serde(_))
    ));
    fs::remove_file(&fixture.0).unwrap();
    assert!(matches!(
        read_with_cache(fixture.path(), 0, 1, &cache),
        Err(AppError::Io(_))
    ));
    assert!(cache.lock().unwrap().0.is_empty());
}

#[test]
fn mutation_during_read_discards_page_and_retries_from_start_once() {
    let fixture = Fixture::new("null\ntrue\nfalse\n");
    let cache = Mutex::new(Cache::default());
    read_page(&fixture, 0, 1, &cache);
    let path = fixture.0.clone();
    let mut first = true;
    AFTER_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            if first {
                first = false;
                fs::write(&path, b"false\nnull\ntrue\n").unwrap();
            }
        }))
    });
    let page = read_with_cache(fixture.path(), 1, 1, &cache).unwrap();
    assert_eq!(page[0].raw, Value::Null);
    AFTER_READ.with(|hook| *hook.borrow_mut() = None);
    read_page(&fixture, 1, 1, &cache);
}

#[test]
fn repeated_mutation_fails_without_publishing_a_cursor() {
    let fixture = Fixture::new("null\ntrue\n");
    let cache = Mutex::new(Cache::default());
    let path = fixture.0.clone();
    AFTER_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"null\n")
                .unwrap();
        }))
    });
    assert!(matches!(
        read_with_cache(fixture.path(), 0, 1, &cache),
        Err(AppError::Other(_))
    ));
    assert!(cache.lock().unwrap().0.is_empty());
}

#[test]
fn changes_after_page_read_retry_append_truncate_replace_and_hidden_rewrite() {
    for operation in ["append", "truncate", "replace", "hidden-rewrite"] {
        let fixture = Fixture::new("null\ntrue\nfalse\n");
        let cache = Mutex::new(Cache::default());
        read_page(&fixture, 0, 1, &cache);
        let path = fixture.0.clone();
        let mut first = true;
        AFTER_READ.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                if !first {
                    return;
                }
                first = false;
                match operation {
                    "append" => {
                        OpenOptions::new()
                            .append(true)
                            .open(&path)
                            .unwrap()
                            .write_all(b"null\n")
                            .unwrap();
                    }
                    "truncate" => fs::write(&path, b"null\n").unwrap(),
                    "replace" => {
                        let replacement = path.with_extension("new");
                        fs::write(&replacement, b"null\nnull\n").unwrap();
                        fs::remove_file(&path).unwrap();
                        fs::rename(replacement, &path).unwrap();
                    }
                    _ => {
                        let modified = fs::metadata(&path).unwrap().modified().unwrap();
                        fs::write(&path, b"null\nnull\nfalse\n").unwrap();
                        File::options()
                            .write(true)
                            .open(&path)
                            .unwrap()
                            .set_times(FileTimes::new().set_modified(modified))
                            .unwrap();
                    }
                }
            }))
        });
        let actual = read_with_cache(fixture.path(), 1, 1, &cache).unwrap();
        AFTER_READ.with(|hook| *hook.borrow_mut() = None);
        let expected = super::super::preview_range_uncached(fixture.path(), 1, 1).unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap(),
            "{operation}"
        );
    }
}

#[test]
fn failed_page_does_not_publish_offsets_past_invalid_utf8() {
    let fixture = Fixture::new(b"null\n\xff\n");
    let cache = Mutex::new(Cache::default());
    read_page(&fixture, 0, 1, &cache);
    assert!(read_with_cache(fixture.path(), 1, 1, &cache).is_err());
    assert!(cache
        .lock()
        .unwrap()
        .0
        .iter()
        .flat_map(|entry| &entry.points)
        .all(|point| point.bytes <= 5));
    fs::write(&fixture.0, b"null\ntrue\n").unwrap();
    assert_eq!(read_page(&fixture, 1, 1, &cache)[0].raw, Value::Bool(true));
}

#[test]
fn cache_limits_entries_and_points_and_poison_falls_back() {
    let fixtures: Vec<_> = (0..MAX_FILES + 3)
        .map(|_| Fixture::new("null\n".repeat(MAX_POINTS + 5)))
        .collect();
    let cache = Mutex::new(Cache::default());
    for fixture in &fixtures {
        read_page(fixture, 0, 1, &cache);
    }
    assert_eq!(cache.lock().unwrap().0.len(), MAX_FILES);
    let fixture = fixtures.last().unwrap();
    for offset in 0..MAX_POINTS + 5 {
        read_page(fixture, offset, 1, &cache);
    }
    assert_eq!(
        cache.lock().unwrap().0.back().unwrap().points.len(),
        MAX_POINTS
    );
    let poisoned = Mutex::new(Cache::default());
    let _ = std::panic::catch_unwind(|| {
        let _lock = poisoned.lock().unwrap();
        panic!("test poisoning");
    });
    read_page(fixture, 2, 2, &poisoned);
}

#[test]
fn byte_budget_evicts_oldest_and_large_sources_use_original_reader() {
    let first = Fixture::new("null\ntrue\n");
    let second = Fixture::new("false\n");
    let cache = Mutex::new(Cache::default());
    read_page(&first, 0, 2, &cache);
    read_page(&second, 0, 1, &cache);
    {
        let mut cache = cache.lock().unwrap();
        let newest_capacity = cache.0.back().unwrap().prefix.capacity();
        cache.trim(newest_capacity);
        assert_eq!(cache.0.len(), 1);
        assert_eq!(cache.0[0].path, second.0);
        assert!(
            cache
                .0
                .iter()
                .map(|entry| entry.prefix.capacity())
                .sum::<usize>()
                <= newest_capacity
        );
    }
    OpenOptions::new()
        .write(true)
        .open(&second.0)
        .unwrap()
        .set_len(MAX_BYTES as u64 + 1)
        .unwrap();
    read_page(&second, 0, 1, &cache);
    assert!(cache.lock().unwrap().0.is_empty());
}

#[test]
fn byte_comparison_checks_middle_chunks_and_short_reads() {
    let bytes = vec![b'x'; 140_000];
    let fixture = Fixture::new(&bytes);
    let mut file = File::open(&fixture.0).unwrap();
    assert!(verify_prefix(&mut file, &bytes).unwrap());
    let mut changed = bytes.clone();
    changed[70_000] = b'y';
    assert!(!verify_prefix(&mut file, &changed).unwrap());
    assert_eq!(
        verify_prefix(&mut file, &vec![b'x'; 140_001])
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}
