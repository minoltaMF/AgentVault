//! Bounded, process-local hints. A cursor never substitutes for opening the
//! source or verifying the complete prefix; only repeated JSON parsing is skipped.
use super::{build_preview_event, preview_capacity_hint, AppError, AppResult, PreviewEvent};
use same_file::Handle;
use serde_json::Value;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

const MAX_FILES: usize = 32;
const MAX_POINTS: usize = 64;
const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
}

impl Stamp {
    fn read(file: &File) -> std::io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
        })
    }
}

#[derive(Clone)]
struct Point {
    events: usize,
    lines: usize,
    bytes: u64,
}

struct Entry {
    path: PathBuf,
    identity: Arc<Handle>,
    stamp: Stamp,
    points: VecDeque<Point>,
    prefix: Arc<Vec<u8>>,
}

#[derive(Default)]
struct Cache(VecDeque<Entry>);

impl Cache {
    fn invalidate(&mut self, path: &Path) {
        self.0.retain(|entry| entry.path != path);
    }

    fn lookup(
        &mut self,
        path: &Path,
        identity: &Handle,
        stamp: &Stamp,
        offset: usize,
    ) -> Option<(Point, Arc<Vec<u8>>)> {
        let index = self.0.iter().position(|entry| entry.path == path)?;
        let entry = self.0.remove(index)?;
        if entry.identity.as_ref() != identity || &entry.stamp != stamp {
            return None;
        }
        let point = entry
            .points
            .iter()
            .filter(|point| point.events <= offset)
            .max_by_key(|point| point.events)
            .cloned()
            .map(|point| (point, Arc::clone(&entry.prefix)));
        self.0.push_back(entry);
        point
    }

    fn store(
        &mut self,
        path: &Path,
        identity: Arc<Handle>,
        stamp: Stamp,
        points: Vec<Point>,
        mut prefix: Vec<u8>,
    ) {
        prefix.shrink_to_fit();
        if prefix.capacity() > MAX_BYTES {
            self.invalidate(path);
            return;
        }
        let mut entry = self
            .0
            .iter()
            .position(|entry| entry.path == path)
            .and_then(|index| self.0.remove(index))
            .filter(|entry| {
                entry.identity == identity && entry.stamp == stamp && {
                    let common = entry.prefix.len().min(prefix.len());
                    entry.prefix[..common] == prefix[..common]
                }
            })
            .unwrap_or_else(|| Entry {
                path: path.into(),
                identity,
                stamp,
                points: VecDeque::new(),
                prefix: Arc::new(Vec::new()),
            });
        if prefix.len() >= entry.prefix.len() {
            entry.prefix = Arc::new(prefix);
        }
        for point in points.into_iter().filter(|point| point.events > 0) {
            entry.points.retain(|old| old.events != point.events);
            entry.points.push_back(point);
            while entry.points.len() > MAX_POINTS {
                entry.points.pop_front();
            }
        }
        if !entry.points.is_empty() {
            self.0.push_back(entry);
        }
        self.trim(MAX_BYTES);
    }

    fn trim(&mut self, byte_limit: usize) {
        while self.0.len() > MAX_FILES
            || self
                .0
                .iter()
                .map(|entry| entry.prefix.capacity())
                .sum::<usize>()
                > byte_limit
        {
            self.0.pop_front();
        }
    }
}

pub(super) fn read(path: &str, offset: usize, limit: usize) -> AppResult<Vec<PreviewEvent>> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    read_with_cache(path, offset, limit, CACHE.get_or_init(Mutex::default))
}

fn invalidate(cache: &Mutex<Cache>, path: &Path) {
    if let Ok(mut cache) = cache.lock() {
        cache.invalidate(path);
    }
}

// Compare every byte from the same open file, leaving its position at the boundary.
// Never reopen by path while accepting a cached byte offset.
fn verify_prefix(file: &mut File, prefix: &[u8]) -> std::io::Result<bool> {
    file.seek(SeekFrom::Start(0))?;
    let mut buffer = [0u8; 64 * 1024];
    for chunk in prefix.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..chunk.len()])?;
        if buffer[..chunk.len()] != *chunk {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_with_cache(
    path: &str,
    offset: usize,
    limit: usize,
    cache: &Mutex<Cache>,
) -> AppResult<Vec<PreviewEvent>> {
    let path_ref = Path::new(path);
    for attempt in 0..2 {
        let mut file = match File::open(path_ref) {
            Ok(file) => file,
            Err(error) => {
                invalidate(cache, path_ref);
                return Err(error.into());
            }
        };
        let guard = Stamp::read(&file).and_then(|stamp| {
            Handle::from_file(file.try_clone()?).map(|identity| (stamp, Arc::new(identity)))
        });
        let (stamp, identity) = match guard {
            Ok(guard) => guard,
            // Optional cache facilities must not make an otherwise readable
            // source unavailable. The old reader still opens and parses it.
            Err(_) => {
                invalidate(cache, path_ref);
                return super::preview_range_uncached(path, offset, limit);
            }
        };
        if stamp.len > MAX_BYTES as u64 {
            invalidate(cache, path_ref);
            return super::preview_range_uncached(path, offset, limit);
        }
        let point = if attempt == 0 {
            cache
                .lock()
                .ok()
                .and_then(|mut cache| cache.lookup(path_ref, &identity, &stamp, offset))
        } else {
            None
        };
        let mut start = Point {
            events: 0,
            lines: 0,
            bytes: 0,
        };
        let mut prefix = Vec::new();
        if let Some((point, saved)) = point {
            let bytes = point.bytes as usize;
            match saved
                .get(..bytes)
                .map(|saved| verify_prefix(&mut file, saved))
            {
                Some(Ok(true)) => {
                    prefix.extend_from_slice(&saved[..bytes]);
                    start = point;
                }
                _ => {
                    invalidate(cache, path_ref);
                    file.seek(SeekFrom::Start(0))?;
                }
            }
        }
        let mut reader = BufReader::new(file);
        let mut position = start;
        let mut points = Vec::with_capacity(2);
        let mut out = Vec::with_capacity(preview_capacity_hint(limit));
        let mut first_parse_error = None;
        let mut line = String::new();
        loop {
            // Keep the start of the requested page as well as its end, so repeat
            // reads and neighbouring pages can reuse independently verified hints.
            if position.events == offset && points.is_empty() {
                points.push(position.clone());
            }
            line.clear();
            let count = reader.read_line(&mut line)?;
            if count == 0 {
                break;
            }
            if count > MAX_BYTES - prefix.len() {
                invalidate(cache, path_ref);
                return super::preview_range_uncached(path, offset, limit);
            }
            prefix.extend_from_slice(line.as_bytes());
            position.bytes += count as u64;
            let physical_line = position.lines;
            position.lines += 1;
            // Match BufRead::lines exactly, including CRLF and a final bare CR.
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            if line.trim().is_empty() {
                continue;
            }
            #[cfg(test)]
            PARSED.with(|count| count.set(count.get() + 1));
            let raw = match serde_json::from_str::<Value>(&line) {
                Ok(raw) => raw,
                Err(error) => {
                    first_parse_error.get_or_insert(error);
                    continue;
                }
            };
            let index = position.events;
            position.events += 1;
            if index < offset {
                continue;
            }
            out.push(build_preview_event(physical_line, raw));
            if out.len() >= limit {
                break;
            }
        }
        if position.events == 0 {
            if let Some(error) = first_parse_error {
                return Err(error.into());
            }
        }
        #[cfg(test)]
        AFTER_READ.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook();
            }
        });
        let mut file = reader.into_inner();
        // Recheck all consumed bytes, not just metadata: same-size rewrites with
        // a restored timestamp must not mix a stale prefix with a fresh page.
        let stable = verify_prefix(&mut file, &prefix).unwrap_or(false)
            && Stamp::read(&file).is_ok_and(|after| after == stamp)
            && Handle::from_path(path_ref).is_ok_and(|after| &after == identity.as_ref());
        if !stable {
            invalidate(cache, path_ref);
            continue;
        }
        points.push(position);
        if let Ok(mut cache) = cache.lock() {
            cache.store(path_ref, identity, stamp, points, prefix);
        }
        return Ok(out);
    }
    Err(AppError::Other(
        "Claude 会话在读取期间持续变化，请重试".into(),
    ))
}

#[cfg(test)]
thread_local! {
    static PARSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static AFTER_READ: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests;
