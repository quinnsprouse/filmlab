use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const STORED_TENSORS: &str = "safetensors";
pub const PHOTO_NAME: &str = "photo";

pub fn cache_dir(env: &str, default_under_caches: &str) -> Option<PathBuf> {
    match std::env::var_os(env) {
        Some(dir) if dir.is_empty() || dir == "off" || dir == "0" => None,
        Some(dir) => Some(PathBuf::from(dir)),
        None => Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Caches/Filmlab").join(default_under_caches)),
    }
}

pub fn mark_used(path: &Path) {
    let _ = std::fs::File::options().write(true).open(path).and_then(|f| f.set_modified(SystemTime::now()));
}

pub fn keep_newest(dir: &Path, max_files: usize, max_bytes: u64) {
    keep_newest_of(dir, STORED_TENSORS, max_files, max_bytes);
}

pub fn keep_newest_of(dir: &Path, extension: &str, max_files: usize, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let meta = std::fs::metadata(&path).ok()?;
            (path.extension()? == extension && meta.is_file()).then_some((meta.modified().ok()?, meta.len(), path))
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    let mut kept_bytes = 0u64;
    for (index, (_, len, path)) in files.into_iter().enumerate() {
        kept_bytes = kept_bytes.saturating_add(len);
        if index >= max_files || kept_bytes > max_bytes {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn replace_atomically(dir: &Path, name: &str, path: &Path, write: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let partial = dir.join(format!(".{name}-{}.partial", std::process::id()));
    let written = write(&partial).and_then(|()| std::fs::rename(&partial, path).map_err(|e| e.to_string()));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}
