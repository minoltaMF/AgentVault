//! Read-only source revisions shared by pages and timelines. Native files are
//! never locked for writing, copied into the source directory, or modified.
use crate::error::{AppError, AppResult};
use crate::models::{PreviewEvent, UserPromptList};
use same_file::Handle;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const CACHE_BYTES: usize = 64 * 1024 * 1024;
const CACHE_FILES: usize = 32;

mod cursor;

#[derive(Debug, Serialize)]
pub struct GuardedPreview<T> {
    pub revision: String,
    pub data: T,
}

pub(crate) fn source_changed() -> AppError {
    AppError::Other("[PREVIEW_SOURCE_CHANGED] 正文来源已变化，请刷新正文后继续。".into())
}

struct FileState {
    path: PathBuf,
    identity: Handle,
    token: String,
    content: Arc<FileContent>,
}

struct FileContent {
    digest: String,
    bytes: Option<Vec<u8>>,
}

fn cache() -> &'static Mutex<VecDeque<Arc<FileState>>> {
    static CACHE: OnceLock<Mutex<VecDeque<Arc<FileState>>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn identity_token() -> AppResult<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| AppError::Other(e.to_string()))?;
    Ok(hex::encode(bytes))
}

fn matches_content(reader: &mut impl Read, expected: &[u8]) -> io::Result<bool> {
    let mut buffer = [0u8; 65536];
    for chunk in expected.chunks(buffer.len()) {
        match reader.read_exact(&mut buffer[..chunk.len()]) {
            Ok(()) if &buffer[..chunk.len()] == chunk => (),
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    // Matching the cached prefix alone is insufficient after an append.
    Ok(reader.read(&mut buffer[..1])? == 0)
}

// A warmed source reuses its allocation only after a complete streaming comparison.
// Larger files use a streaming digest without retaining the transcript in memory.
fn read_content(
    file: &mut File,
    len: u64,
    previous: Option<&Arc<FileContent>>,
) -> io::Result<Arc<FileContent>> {
    if let Some(previous) = previous {
        if let Some(bytes) = previous
            .bytes
            .as_ref()
            .filter(|bytes| bytes.len() as u64 == len)
        {
            if matches_content(file, bytes)? {
                return Ok(Arc::clone(previous));
            }
            file.rewind()?;
        }
    }
    let mut bytes = (len <= CACHE_BYTES as u64).then(|| Vec::with_capacity(len as usize));
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        if let Some(content) = bytes.as_mut() {
            if content.len().saturating_add(count) <= CACHE_BYTES {
                content.extend_from_slice(&buffer[..count]);
                continue;
            }
            hasher.update(content);
            bytes = None;
        }
        hasher.update(&buffer[..count]);
    }
    if let Some(content) = bytes.as_mut() {
        content.shrink_to_fit();
    }
    let digest = match bytes.as_ref() {
        Some(content) => hex::encode(Sha256::digest(content)),
        None => hex::encode(hasher.finalize()),
    };
    Ok(Arc::new(FileContent { digest, bytes }))
}

fn file_state(path: &Path) -> AppResult<Arc<FileState>> {
    let mut file = File::open(path)?;
    let before = file.metadata()?;
    if !before.is_file() {
        return Err(AppError::Path("正文来源不是普通文件".into()));
    }
    let identity = Handle::from_file(file.try_clone()?)?;
    let previous = cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|entry| entry.path == path && entry.identity == identity)
        .cloned();
    let content = read_content(
        &mut file,
        before.len(),
        previous.as_ref().map(|entry| &entry.content),
    )?;
    let after = file.metadata()?;
    if before.len() != after.len()
        || before.modified()? != after.modified()?
        || Handle::from_path(path)? != identity
    {
        return Err(source_changed());
    }
    let mut entries = cache().lock().unwrap_or_else(|e| e.into_inner());
    // A concurrent reader of the same identity must use its already-issued token.
    let existing = entries
        .iter()
        .find(|old| old.path == path && old.identity == identity)
        .or(previous.as_ref());
    let token = match existing {
        Some(old) => old.token.clone(),
        None => identity_token()?,
    };
    let state = Arc::new(FileState {
        path: path.into(),
        identity,
        token,
        content,
    });
    entries.retain(|entry| entry.path != path);
    entries.push_back(Arc::clone(&state));
    trim_cache(&mut entries, CACHE_FILES, CACHE_BYTES);
    Ok(state)
}

fn trim_cache(entries: &mut VecDeque<Arc<FileState>>, max_files: usize, max_bytes: usize) {
    while entries.len() > max_files
        || entries
            .iter()
            .map(|entry| entry.content.bytes.as_ref().map_or(0, Vec::capacity))
            .sum::<usize>()
            > max_bytes
    {
        entries.pop_front();
    }
}

fn validate_plain_file(path: &Path) -> AppResult<()> {
    let absolute = std::path::absolute(path)?;
    let parent = absolute
        .parent()
        .ok_or_else(|| AppError::Path("正文路径无效".into()))?;
    crate::readonly_source::validate_file(parent, &absolute)
}

pub(crate) fn open_database(path: &Path) -> AppResult<rusqlite::Connection> {
    let path = std::path::absolute(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| AppError::Path("正文数据库路径无效".into()))?;
    crate::readonly_source::open_db(parent, &path)
}

fn source_files(provider: &str, path: &str) -> AppResult<Vec<PathBuf>> {
    match provider {
        "codex" | "claude" => validate_plain_file(Path::new(path))?,
        "qoder" => crate::qoder_sessions::validate_preview(path)?,
        "workbuddy" => crate::workbuddy_sessions::validate_preview(path)?,
        "grok" => crate::grok_sessions::validate_preview(path)?,
        "pi" => crate::pi_sessions::validate_preview(path)?,
        "qwen" => crate::qwen_sessions::validate_preview(path)?,
        "copilot" => crate::copilot_sessions::validate_preview(path)?,
        "antigravity" => crate::antigravity_sessions::validate_preview(path)?,
        "dsh" => crate::dsh_sessions::validate_preview(path)?,
        "cline" => return crate::cline_sessions::preview_files(path),
        _ => return Err(AppError::Other(format!("不支持的 provider: {provider}"))),
    }
    Ok(vec![PathBuf::from(path)])
}

fn revision(provider: &str, path: &str, parts: &[Arc<FileState>]) -> String {
    let mut hash = Sha256::new();
    hash.update(provider.as_bytes());
    hash.update([0]);
    hash.update(path.as_bytes());
    for part in parts {
        hash.update([0]);
        hash.update(part.token.as_bytes());
        hash.update(part.content.digest.as_bytes());
    }
    format!("preview-v1:{}", hex::encode(hash.finalize()))
}

fn expect_revision(actual: &str, expected: Option<&str>) -> AppResult<()> {
    if expected.is_some_and(|value| value != actual) {
        Err(source_changed())
    } else {
        Ok(())
    }
}

fn file_read<T>(
    provider: &str,
    path: &str,
    expected: Option<&str>,
    read: impl FnOnce() -> AppResult<T>,
) -> AppResult<GuardedPreview<T>> {
    let paths = source_files(provider, path)?;
    let before = paths
        .iter()
        .map(|path| file_state(path))
        .collect::<AppResult<Vec<_>>>()?;
    let version = revision(provider, path, &before);
    expect_revision(&version, expected)?;
    let result = read();
    let after_paths = source_files(provider, path)?;
    if paths != after_paths {
        return Err(source_changed());
    }
    let after = paths
        .iter()
        .map(|path| file_state(path))
        .collect::<AppResult<Vec<_>>>()?;
    if before
        .iter()
        .zip(&after)
        .any(|(a, b)| a.identity != b.identity || a.content.digest != b.content.digest)
    {
        return Err(source_changed());
    }
    Ok(GuardedPreview {
        revision: version,
        data: result?,
    })
}

fn database_events(provider: &str, path: &str) -> Option<AppResult<Vec<PreviewEvent>>> {
    Some(match provider {
        "hermes" => crate::hermes_sessions::events(path, None),
        "zcode" => crate::zcode_sessions::events(path, None),
        "opencode" => crate::opencode_sessions::load_preview_events_guarded(path),
        _ => return None,
    })
}

fn events_revision(provider: &str, path: &str, events: &[PreviewEvent]) -> AppResult<String> {
    // Serialize directly into the digest, avoiding a second full JSON allocation.
    let mut hash = Sha256::new();
    hash.update(provider.as_bytes());
    hash.update([0]);
    hash.update(path.as_bytes());
    hash.update([0]);
    {
        // Batch the serializer's small writes without allocating another copy
        // of the session or changing the bytes used in the revision.
        let mut writer = io::BufWriter::new(&mut hash);
        serde_json::to_writer(&mut writer, events)?;
        writer.flush()?;
    }
    Ok(format!("preview-v1:{}", hex::encode(hash.finalize())))
}

pub fn range(
    provider: Option<String>,
    path: String,
    offset: usize,
    limit: usize,
    expected: Option<String>,
) -> AppResult<GuardedPreview<Vec<PreviewEvent>>> {
    let provider = provider.as_deref().unwrap_or("codex");
    let result = if provider == "cursor" {
        cursor::read(&path, expected.as_deref(), |events| {
            events.iter().skip(offset).take(limit).cloned().collect()
        })
    } else if let Some(events) = database_events(provider, &path) {
        events.and_then(|events| {
            let revision = events_revision(provider, &path, &events)?;
            expect_revision(&revision, expected.as_deref())?;
            Ok(GuardedPreview {
                revision,
                data: events.into_iter().skip(offset).take(limit).collect(),
            })
        })
    } else {
        file_read(provider, &path, expected.as_deref(), || {
            crate::rollout::preview_session_range(
                Some(provider.into()),
                path.clone(),
                offset,
                limit,
            )
        })
    };
    result.map_err(crate::rollout::classify_preview_read_error)
}

pub fn prompts(
    provider: Option<String>,
    path: String,
    expected: Option<String>,
) -> AppResult<GuardedPreview<UserPromptList>> {
    let provider = provider.as_deref().unwrap_or("codex");
    let result = if provider == "cursor" {
        cursor::read(&path, expected.as_deref(), |events| {
            crate::rollout::user_prompts_from_events(events, |event| {
                matches!(event.role.as_str(), "assistant" | "reasoning" | "tool_call")
            })
        })
    } else if let Some(events) = database_events(provider, &path) {
        events.and_then(|events| {
            let revision = events_revision(provider, &path, &events)?;
            expect_revision(&revision, expected.as_deref())?;
            let data = crate::rollout::user_prompts_from_events(events, |event| {
                if provider == "opencode" {
                    matches!(event.role.as_str(), "assistant" | "reasoning" | "tool_call")
                } else {
                    event
                        .raw
                        .get("message")
                        .and_then(|m| m.get("role"))
                        .and_then(serde_json::Value::as_str)
                        == Some("assistant")
                }
            });
            Ok(GuardedPreview { revision, data })
        })
    } else {
        file_read(provider, &path, expected.as_deref(), || {
            crate::rollout::preview_session_user_prompts(Some(provider.into()), path.clone())
        })
    };
    result.map_err(crate::rollout::classify_preview_read_error)
}

#[cfg(test)]
mod tests;
