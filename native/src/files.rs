use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);
const WRITERS: usize = 3;
const SETTLE: Duration = Duration::from_millis(150);

/// The temporary file `path` is written to before it replaces `path`: hidden, beside it, and unique to this write.
fn temporary(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{} has no file name", path.display())))?;
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Ok(path.with_file_name(format!(".{}.{}-{n}.tmp", name.to_string_lossy(), std::process::id())))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Durability {
    Flushed,
    Ordered,
}

// why: F_BARRIERFSYNC is macOS's cheap ordering fsync: the file's bytes reach the disk before the rename that follows
// it, without the full drive-cache flush of F_FULLFSYNC that takes milliseconds per file
fn barrier(file: &File) -> io::Result<()> {
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == 0 { Ok(()) } else { file.sync_all() }
}

fn replace(path: &Path, bytes: &[u8], durability: Durability) -> io::Result<PathBuf> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let temp = temporary(&target)?;
    let written = (|| {
        let mut file = File::create(&temp)?;
        file.write_all(bytes)?;
        if let Ok(meta) = fs::metadata(&target) {
            file.set_permissions(meta.permissions())?;
        }
        match durability {
            Durability::Flushed => file.sync_all()?,
            Durability::Ordered => barrier(&file)?,
        }
        fs::rename(&temp, &target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written?;
    Ok(target)
}

fn sync_dir(dir: &Path) {
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
}

// why: a crash or power cut during a plain write leaves the file truncated; written whole and flushed to disk under
// another name first, the rename swaps it in at once, so the file is always the old one or the new one
/// Replaces `path` with `bytes` now and durably, keeping the permissions it had and writing through a link to the file
/// it names. A write of the same file still queued by `write_atomic_soon` is dropped, so it can't land after this one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    supersede(path);
    let target = replace(path, bytes, Durability::Flushed)?;
    if let Some(dir) = target.parent() {
        sync_dir(dir);
    }
    Ok(())
}

/// Replaces `path` with `bytes` as `write_atomic` does, ordered on disk but without a full flush per file: its folder
/// is flushed once with every other folder written since, when the writers next go idle or `flush_writes` runs.
pub fn write_replacing(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let target = replace(path, bytes, Durability::Ordered)?;
    if let Some(dir) = target.parent() {
        let mut queue = lock();
        queue.dirs.insert(dir.to_path_buf());
        queue.touched = Some(Instant::now());
        drop(queue);
        start_writers();
        QUEUED.1.notify_all();
    }
    Ok(())
}

/// Replaces `path` with `bytes` as `write_replacing` does, on a writer thread; of writes asked of one file before the
/// writers reach it only the newest lands.
pub fn write_atomic_soon(path: PathBuf, bytes: Vec<u8>) {
    start_writers();
    lock().enqueue(path, bytes);
    QUEUED.1.notify_all();
}

/// Waits until every write queued by `write_atomic_soon` has landed and every folder written to has been flushed.
pub fn flush_writes() {
    if !STARTED.is_completed() {
        return;
    }
    let mut queue = lock();
    queue.flushes += 1;
    QUEUED.1.notify_all();
    while !queue.idle() || !queue.dirs.is_empty() {
        queue = QUEUED.1.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
    queue.flushes -= 1;
}

#[derive(Default)]
struct Queue {
    pending: HashMap<PathBuf, Vec<u8>>,
    order: VecDeque<PathBuf>,
    writing: HashSet<PathBuf>,
    dirs: HashSet<PathBuf>,
    syncing: bool,
    touched: Option<Instant>,
    flushes: usize,
}

impl Queue {
    fn idle(&self) -> bool {
        self.order.is_empty() && self.writing.is_empty() && !self.syncing
    }

    fn enqueue(&mut self, path: PathBuf, bytes: Vec<u8>) {
        if self.pending.insert(path.clone(), bytes).is_none() {
            self.order.push_back(path);
        }
    }

    fn next(&mut self) -> Option<(PathBuf, Vec<u8>)> {
        let at = self.order.iter().position(|p| !self.writing.contains(p))?;
        let path = self.order.remove(at)?;
        let bytes = self.pending.remove(&path)?;
        self.writing.insert(path.clone());
        Some((path, bytes))
    }
}

static QUEUED: LazyLock<(Mutex<Queue>, Condvar)> = LazyLock::new(|| (Mutex::default(), Condvar::new()));
static STARTED: Once = Once::new();

fn lock() -> MutexGuard<'static, Queue> {
    QUEUED.0.lock().unwrap_or_else(|e| e.into_inner())
}

fn supersede(path: &Path) {
    let mut queue = lock();
    if queue.pending.remove(path).is_some() {
        queue.order.retain(|p| p != path);
    }
    while queue.writing.contains(path) {
        queue = QUEUED.1.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

fn start_writers() {
    STARTED.call_once(|| {
        for at in 0..WRITERS {
            let _ = std::thread::Builder::new().name(format!("filmlab-writer-{at}")).spawn(writer);
        }
    });
}

enum Job {
    Write(PathBuf, Vec<u8>),
    Sync(Vec<PathBuf>),
}

fn next_job() -> Job {
    let mut queue = lock();
    loop {
        if let Some((path, bytes)) = queue.next() {
            return Job::Write(path, bytes);
        }
        if queue.idle() && !queue.dirs.is_empty() {
            let quiet = queue.touched.map_or(SETTLE, |at| at.elapsed());
            if queue.flushes > 0 || quiet >= SETTLE {
                queue.syncing = true;
                return Job::Sync(queue.dirs.drain().collect());
            }
            queue = QUEUED.1.wait_timeout(queue, SETTLE - quiet).unwrap_or_else(|e| e.into_inner()).0;
            continue;
        }
        queue = QUEUED.1.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

fn writer() {
    loop {
        match next_job() {
            Job::Write(path, bytes) => {
                let landed = replace(&path, &bytes, Durability::Ordered);
                let mut queue = lock();
                queue.writing.remove(&path);
                queue.touched = Some(Instant::now());
                if let Ok(target) = landed
                    && let Some(dir) = target.parent()
                {
                    queue.dirs.insert(dir.to_path_buf());
                }
            }
            Job::Sync(dirs) => {
                for dir in &dirs {
                    sync_dir(dir);
                }
                lock().syncing = false;
            }
        }
        QUEUED.1.notify_all();
    }
}

pub fn is_temporary(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

pub fn trash_item(path: &Path) -> Result<PathBuf, String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};

    let ns_path = NSString::from_str(&path.to_string_lossy());
    let url = NSURL::fileURLWithPath(&ns_path);
    let fm = NSFileManager::defaultManager();
    let mut resulting = None;
    fm.trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting))
        .map_err(|e| e.localizedDescription().to_string())?;
    let trashed = resulting
        .and_then(|u| u.path())
        .map(|p| PathBuf::from(p.to_string()))
        .unwrap_or_else(|| path.to_path_buf());
    Ok(trashed)
}

pub fn put_back_item(trashed: &Path, original: &Path) -> Result<(), String> {
    if original.exists() {
        return Err(format!("{} already exists", original.display()));
    }
    if let Some(parent) = original.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::rename(trashed, original).map_err(|e| e.to_string())
}

pub fn file_url_to_path(raw: &str) -> Option<PathBuf> {
    use objc2_foundation::{NSString, NSURL};

    if raw.starts_with('/') {
        return Some(PathBuf::from(raw));
    }
    let ns = NSString::from_str(raw);
    let url = NSURL::URLWithString(&ns)?;
    if !url.isFileURL() {
        return None;
    }
    url.path().map(|p| PathBuf::from(p.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("filmlab-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rapid_writes_of_one_file_collapse_to_the_newest() {
        let mut queue = Queue::default();
        let (a, b) = (PathBuf::from("/a"), PathBuf::from("/b"));
        for n in 0..1000u32 {
            queue.enqueue(a.clone(), n.to_le_bytes().to_vec());
        }
        queue.enqueue(b.clone(), vec![7]);
        let first = queue.next().unwrap();
        assert_eq!(first, (a.clone(), 999u32.to_le_bytes().to_vec()));
        queue.enqueue(a.clone(), vec![1]);
        assert_eq!(queue.next(), Some((b.clone(), vec![7])));
        assert_eq!(queue.next(), None, "a file being written waits for its write to finish");
        queue.writing.remove(&a);
        assert_eq!(queue.next(), Some((a, vec![1])));
        assert_eq!(queue.next(), None);
    }

    #[test]
    fn queued_writes_land_the_newest_bytes_and_leave_no_temporary_files() {
        let dir = scratch("soon");
        let paths: Vec<PathBuf> = (0..8).map(|n| dir.join(format!("{n}.xmp"))).collect();
        for round in 0..200 {
            for path in &paths {
                write_atomic_soon(path.clone(), format!("{round}").into_bytes());
            }
        }
        flush_writes();
        for path in &paths {
            assert_eq!(fs::read_to_string(path).unwrap(), "199");
        }
        let left = fs::read_dir(&dir).unwrap().flatten().filter(|e| is_temporary(&e.file_name().to_string_lossy())).count();
        assert_eq!(left, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_now_is_not_overtaken_by_an_older_queued_one() {
        let dir = scratch("now");
        let path = dir.join("prefs.json");
        for n in 0..50 {
            write_atomic_soon(path.clone(), format!("queued {n}").into_bytes());
        }
        write_atomic(&path, b"now").unwrap();
        flush_writes();
        assert_eq!(fs::read_to_string(&path).unwrap(), "now");
        write_replacing(&path, b"replaced").unwrap();
        flush_writes();
        assert_eq!(fs::read_to_string(&path).unwrap(), "replaced");
        let _ = fs::remove_dir_all(&dir);
    }
}
