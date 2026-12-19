use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use gpui_kit::{AppContext, Context, Entity};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::files;
use crate::film::FilmSettings;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub name: String,
    pub settings: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film: Option<Value>,
    #[serde(default)]
    pub at: String,
}

impl Snapshot {
    pub fn film_settings(&self) -> Option<FilmSettings> {
        self.film.as_ref().and_then(FilmSettings::of)
    }
}

pub struct SnapshotStore {
    all: BTreeMap<String, Vec<Snapshot>>,
    revision: u64,
    queued_revision: Cell<u64>,
    file: Option<PathBuf>,
}

fn snapshots_file() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/Filmlab/snapshots.json"))
}

impl SnapshotStore {
    pub fn load() -> SnapshotStore {
        SnapshotStore::load_from(snapshots_file())
    }

    fn load_from(file: Option<PathBuf>) -> SnapshotStore {
        let all = file
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        SnapshotStore { all, revision: 0, queued_revision: Cell::new(0), file }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn list(&self, photo_key: &str) -> &[Snapshot] {
        self.all.get(photo_key).map_or(&[], Vec::as_slice)
    }

    pub fn get(&self, photo_key: &str, name: &str) -> Option<&Snapshot> {
        self.list(photo_key).iter().find(|s| s.name == name)
    }

    pub fn next_default_name(&self, photo_key: &str) -> String {
        let existing = self.list(photo_key);
        for n in 1..1000 {
            let cand = format!("Snapshot {n}");
            if !existing.iter().any(|s| s.name == cand) {
                return cand;
            }
        }
        "Snapshot".into()
    }

    pub fn save(&mut self, photo_key: &str, name: String, settings: Value, film: Option<FilmSettings>, cx: &mut Context<Self>) {
        let list = self.all.entry(photo_key.to_string()).or_default();
        list.retain(|s| s.name != name);
        list.push(Snapshot {
            name,
            settings,
            film: film.map(|f| f.normalized().to_value()),
            at: crate::ui::rail::store::iso_now(),
        });
        self.changed();
        cx.notify();
    }

    pub fn rename(&mut self, photo_key: &str, old_name: &str, new_name: String, cx: &mut Context<Self>) -> bool {
        let new_name = new_name.trim().to_string();
        if new_name.is_empty() || new_name == old_name {
            return false;
        }
        let Some(list) = self.all.get_mut(photo_key) else { return false };
        if list.iter().any(|s| s.name == new_name) {
            return false;
        }
        let Some(entry) = list.iter_mut().find(|s| s.name == old_name) else { return false };
        entry.name = new_name;
        self.changed();
        cx.notify();
        true
    }

    pub fn delete(&mut self, photo_key: &str, name: &str, cx: &mut Context<Self>) -> bool {
        let Some(list) = self.all.get_mut(photo_key) else { return false };
        let before = list.len();
        list.retain(|s| s.name != name);
        if list.len() == before {
            return false;
        }
        if list.is_empty() {
            self.all.remove(photo_key);
        }
        self.changed();
        cx.notify();
        true
    }

    pub fn flush_now(&self) {
        if self.queued_revision.get() != self.revision {
            self.persist_soon();
        }
    }

    fn changed(&mut self) {
        self.revision += 1;
        self.persist_soon();
    }

    fn persist_soon(&self) {
        let Some(path) = &self.file else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(bytes) = serde_json::to_vec(&self.all) {
            files::write_atomic_soon(path.clone(), bytes);
            self.queued_revision.set(self.revision);
        }
    }
}

pub fn new_store(cx: &mut gpui_kit::App) -> Entity<SnapshotStore> {
    cx.new(|_| SnapshotStore::load())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(name: &str) -> Snapshot {
        Snapshot { name: name.into(), settings: Value::Null, film: None, at: String::new() }
    }

    #[test]
    fn edits_land_through_the_writers_and_quitting_rewrites_nothing_already_queued() {
        let dir = std::env::temp_dir().join(format!("filmlab-snapshots-{}", std::process::id()));
        let file = dir.join("snapshots.json");
        let mut store = SnapshotStore::load_from(Some(file.clone()));
        store.all.entry("photo".into()).or_default().push(snapshot("Snapshot 1"));
        store.changed();
        files::flush_writes();
        let reloaded = SnapshotStore::load_from(Some(file.clone()));
        assert_eq!(reloaded.list("photo").len(), 1);
        std::fs::remove_file(&file).expect("remove snapshots");
        store.flush_now();
        files::flush_writes();
        assert!(!file.exists(), "a quit with nothing new must not write");
        store.revision += 1;
        store.flush_now();
        files::flush_writes();
        assert!(file.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
