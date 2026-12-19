use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime};

use filmlab_engine::core::{self, Engine};
use futures::StreamExt as _;
use gpui_kit::{App, AppContext, Context, Entity, RenderImage, Task};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cache;
use crate::film::{FilmSettings, render_film};
use crate::pictures::{Picture, Pictures, Source, image_of};
use crate::settings::Settings;
use crate::stocks;

const RAW: [&str; 15] = ["dng", "cr3", "cr2", "arw", "nef", "nrw", "raf", "rw2", "rwl", "orf", "pef", "srw", "erf", "3fr", "iiq"];
const IMAGE: [&str; 8] = ["jpg", "jpeg", "png", "tif", "tiff", "webp", "heic", "heif"];
const THUMBNAIL_EDGE: usize = 480;
const THUMBNAIL_SOURCE: usize = 512;
const INDEXERS: usize = 2;
const PROBERS: usize = 4;
const MAX_ACTIVE_WRITES: usize = 4;
const LOADERS: usize = 4;
const NOTIFY_EVERY: Duration = Duration::from_millis(33);
const WATCH_DEBOUNCE: Duration = Duration::from_millis(250);
const SELF_WRITE_TTL: Duration = Duration::from_secs(5);
const EXPORT_IGNORE_TTL: Duration = Duration::from_secs(15);
const MANIFEST_SETTLE: Duration = Duration::from_secs(3);
const KEEPER_RATING: u8 = 3;

#[derive(Clone, Debug)]
pub struct PhotoFile {
    pub id: String,
    pub name: String,
    pub stem: String,
    pub raw: bool,
    pub path: PathBuf,
    pub sidecar: Option<PathBuf>,
    pub companion: Option<PathBuf>,
    pub canonical_key: String,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubfolderInfo {
    pub name: String,
    pub path: PathBuf,
    pub photo_count: usize,
}

/// What a photo's probe says about it, as the library keeps it for every photo: its facts (also as the JSON the
/// engine reads) and its default settings. The camera's XMP packet isn't kept once the photo's state is known; it is
/// read again from the probe cache if the photo ever loses its sidecar.
#[derive(Clone, Debug)]
pub struct Probed {
    pub facts: Value,
    pub defaults: Settings,
    facts_json: Arc<str>,
    embeds_xmp: bool,
}

impl Probed {
    pub fn facts_str(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.facts_json)
    }
}

/// The engine's probe of a photo as it comes, with the camera's XMP packet.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Probe {
    facts: Value,
    defaults: Settings,
    embedded_xmp: Option<String>,
}

impl Probe {
    fn read(json: &str) -> Result<Probe, String> {
        serde_json::from_str(json).map_err(|e| e.to_string())
    }

    /// The probe as the library keeps it, and the photo's state from its sidecar, else the camera's XMP.
    fn kept(self, sidecar: Option<&str>) -> Result<(Probed, PhotoState), String> {
        let (probed, embedded_xmp) = self.split();
        let state = state_of(&probed, sidecar.or(embedded_xmp.as_deref()))?;
        Ok((probed, state))
    }

    fn split(self) -> (Probed, Option<String>) {
        let Probe { facts, defaults, embedded_xmp } = self;
        let probed = Probed { facts_json: Arc::from(facts.to_string()), facts, defaults, embeds_xmp: embedded_xmp.is_some() };
        (probed, embedded_xmp)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PhotoState {
    pub settings: Settings,
    pub rating: u8,
    pub flag: String,
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film: Option<Value>,
}

impl PhotoState {
    pub fn film(&self) -> Option<FilmSettings> {
        self.film.as_ref().and_then(FilmSettings::of)
    }
}

#[derive(Clone)]
pub struct PhotoRecord {
    pub file: PhotoFile,
    pub probed: Option<Probed>,
    pub state: Option<PhotoState>,
    pub film: Option<u64>,
    pub error: Option<String>,
}

impl PhotoRecord {
    fn of(file: PhotoFile) -> PhotoRecord {
        PhotoRecord { file, probed: None, state: None, film: None, error: None }
    }

    pub fn indexed(&self) -> bool {
        self.film.is_some() || self.error.is_some()
    }

    fn worth_analysing_first(&self) -> bool {
        self.state.as_ref().is_some_and(|s| s.flag == "pick" || (s.rating >= KEEPER_RATING && s.flag != "reject"))
    }

    fn analysable(&self) -> bool {
        self.error.is_none() && self.probed.is_some() && self.state.as_ref().is_some_and(|s| s.flag != "reject")
    }

    pub fn is_edited(&self) -> bool {
        let Some(state) = &self.state else { return false };
        if state.film().is_some_and(|f| f.has_look()) {
            return true;
        }
        self.probed.as_ref().is_some_and(|p| state.settings != p.defaults)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Saving {
    Idle,
    Saving,
    Saved,
    Failed,
}

#[derive(Clone, Debug)]
pub enum Patch {
    Flag(String),
    Rating(u8),
    Label(Option<String>),
    Replace { settings: Settings, film: Option<Value> },
    Merge { partial: Value, film: Option<Option<Value>> },
}

#[derive(Clone, Debug)]
pub struct TrashPlan {
    pub id: String,
    pub path: PathBuf,
    pub companion: Option<PathBuf>,
    pub sidecar: Option<PathBuf>,
}

#[derive(Clone)]
pub struct DiskFence(Disk);

impl DiskFence {
    pub fn fence_tombstone(&self, path: &Path) {
        self.0.fence_tombstone(path);
    }
}

#[derive(Clone, Debug)]
pub struct TrashedPhoto {
    pub id: String,
    pub original_path: PathBuf,
    pub trashed_path: PathBuf,
    pub companion: Option<(PathBuf, PathBuf)>,
    pub sidecar: Option<(PathBuf, PathBuf)>,
}

pub struct Library {
    pub folder: Option<PathBuf>,
    pub include_subfolders: bool,
    pub subfolders: Vec<SubfolderInfo>,
    pub photos: Vec<PhotoRecord>,
    pub saving: Saving,
    pub save_error: Option<String>,
    generation: usize,
    // why: one sidecar write at a time per file, with only the newest waiting behind it, so two quick saves of a
    // photo can't land on disk out of order
    writing: HashMap<PathBuf, Option<Write>>,
    write_queue: VecDeque<Write>,
    active_writes: usize,
    unsaved: HashMap<PathBuf, Write>,
    writes: u64,
    disk: Disk,
    failed: HashSet<String>,
    pending_patches: HashMap<String, Vec<Patch>>,
    export_ignores: Arc<Mutex<HashMap<PathBuf, Instant>>>,
    watcher: Option<RecommendedWatcher>,
    watcher_task: Option<Task<()>>,
    reconciling: bool,
    reconcile_again: bool,
    reconcile_paths: Vec<PathBuf>,
    pub external_reloads: HashMap<String, u64>,
    external_seq: u64,
    by_id: HashMap<String, usize>,
    structure_revision: u64,
    asset_revision: u64,
    scanning: bool,
    priority: Option<String>,
    pictures: Pictures,
    loading: HashSet<String>,
    previewless: HashSet<String>,
    unrendered: VecDeque<String>,
    rendering: HashSet<String>,
    busy_slots: u8,
    probe_queue: VecDeque<PhotoFile>,
    probers: usize,
    unknown: HashSet<String>,
    refreshing: HashMap<String, bool>,
    notifying: bool,
    previews: usize,
    manifest: SharedManifest,
    manifest_pending: bool,
}

type SharedManifest = Arc<RwLock<cache::Manifest>>;

fn read(manifest: &SharedManifest) -> RwLockReadGuard<'_, cache::Manifest> {
    manifest.read().unwrap_or_else(|e| e.into_inner())
}

fn write(manifest: &SharedManifest) -> RwLockWriteGuard<'_, cache::Manifest> {
    manifest.write().unwrap_or_else(|e| e.into_inner())
}

enum Scanned {
    Photos(Vec<PhotoFile>),
    Subfolders(Vec<SubfolderInfo>),
}

#[derive(Clone)]
struct Write {
    id: String,
    target: PathBuf,
    facts: String,
    state: PhotoState,
    refresh: bool,
    order: u64,
    generation: usize,
}

#[derive(Default)]
struct Slot {
    newest: u64,
    tombstoned: bool,
}

#[derive(Default)]
struct DiskInner {
    slots: HashMap<PathBuf, Arc<Mutex<Slot>>>,
    tombstones: HashSet<PathBuf>,
    self_writes: HashMap<PathBuf, (u64, Instant)>,
}

#[derive(Clone, Default)]
struct Disk(Arc<Mutex<DiskInner>>);

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

impl Disk {
    fn write(&self, write: &Write) -> Result<(), String> {
        let slot = {
            let mut inner = self.0.lock().map_err(|e| e.to_string())?;
            if inner.tombstones.contains(&write.target) {
                return Ok(());
            }
            inner.slots.entry(write.target.clone()).or_default().clone()
        };
        let mut slot = slot.lock().map_err(|e| e.to_string())?;
        if slot.tombstoned || slot.newest >= write.order {
            return Ok(());
        }
        let existing = std::fs::read_to_string(&write.target).ok();
        let state = serde_json::to_string(&write.state).map_err(|e| e.to_string())?;
        let text = core::write_sidecar(&write.facts, &state, existing)?;
        let digest = hash_bytes(text.as_bytes());
        crate::files::write_replacing(&write.target, text.as_bytes()).map_err(|e| e.to_string())?;
        slot.newest = write.order;
        if let Ok(mut inner) = self.0.lock() {
            let now = Instant::now();
            inner.self_writes.retain(|_, (_, at)| now.duration_since(*at) <= SELF_WRITE_TTL);
            inner.self_writes.insert(write.target.clone(), (digest, now));
        }
        Ok(())
    }

    fn tombstone(&self, path: &Path) {
        if let Ok(mut inner) = self.0.lock() {
            inner.tombstones.insert(path.to_path_buf());
        }
    }

    fn fence_tombstone(&self, path: &Path) {
        let slot = {
            let Ok(mut inner) = self.0.lock() else { return };
            inner.tombstones.insert(path.to_path_buf());
            inner.slots.entry(path.to_path_buf()).or_default().clone()
        };
        if let Ok(mut guard) = slot.lock() {
            guard.tombstoned = true;
        }
    }

    fn untombstone(&self, path: &Path) {
        let slot = {
            let Ok(mut inner) = self.0.lock() else { return };
            inner.tombstones.remove(path);
            inner.slots.get(path).cloned()
        };
        if let Some(slot) = slot
            && let Ok(mut guard) = slot.lock()
        {
            guard.tombstoned = false;
        }
    }

    fn is_tombstoned(&self, path: &Path) -> bool {
        self.0.lock().is_ok_and(|inner| inner.tombstones.contains(path))
    }

    fn is_self_write(&self, path: &Path, bytes: &[u8]) -> bool {
        let Ok(mut inner) = self.0.lock() else { return false };
        let now = Instant::now();
        inner.self_writes.retain(|_, (_, at)| now.duration_since(*at) <= SELF_WRITE_TTL);
        inner.self_writes.get(path).is_some_and(|(digest, _)| *digest == hash_bytes(bytes))
    }
}

fn extension(name: &str) -> String {
    Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn stem(name: &str) -> String {
    Path::new(name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| name.to_string())
}

fn natural_key(s: &str) -> Vec<(String, u64)> {
    let mut parts: Vec<(String, u64)> = Vec::new();
    let mut text = String::new();
    let mut digits = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            if !digits.is_empty() {
                parts.push((std::mem::take(&mut text), digits.parse().unwrap_or(0)));
                digits.clear();
            }
            text.extend(c.to_lowercase());
        }
    }
    parts.push((text, digits.parse().unwrap_or(0)));
    parts
}

fn canonical_key_of(path: &Path) -> String {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().into_owned()
}

fn modified_of(path: &Path, sidecar: Option<&Path>) -> Option<SystemTime> {
    let photo_time = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let sidecar_time = sidecar.and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    match (photo_time, sidecar_time) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// The folder a scan starts from, as given and as resolved once, so each photo's canonical key is a join, not a
/// `realpath` of its own.
struct Root {
    given: PathBuf,
    canonical: PathBuf,
}

impl Root {
    fn of(folder: &Path) -> Root {
        Root { given: folder.to_path_buf(), canonical: std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf()) }
    }
}

/// One folder's entries read once: its photo files grouped by stem, and the folders inside it.
struct Listing {
    by_stem: HashMap<String, Vec<String>>,
    folders: Vec<(String, PathBuf)>,
}

fn list(dir: &Path) -> Listing {
    let mut listing = Listing { by_stem: HashMap::new(), folders: Vec::new() };
    let Ok(entries) = std::fs::read_dir(dir) else { return listing };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        match entry.file_type() {
            Ok(t) if t.is_file() => listing.by_stem.entry(stem(&name).to_lowercase()).or_default().push(name),
            Ok(t) if t.is_dir() => listing.folders.push((name, entry.path())),
            _ => {}
        }
    }
    listing
}

fn is_raw(name: &str) -> bool {
    RAW.contains(&extension(name).as_str())
}

fn is_image(name: &str) -> bool {
    IMAGE.contains(&extension(name).as_str())
}

fn photo_count(listing: &Listing) -> usize {
    listing.by_stem.values().filter(|group| group.iter().any(|n| is_raw(n) || is_image(n))).count()
}

fn photos_of(root: &Root, dir: &Path, listing: &Listing) -> Vec<PhotoFile> {
    use rayon::prelude::*;
    let relative = dir.strip_prefix(&root.given).ok().filter(|p| !p.as_os_str().is_empty());
    let prefix = relative.map(|p| p.to_string_lossy().replace('\\', "/"));
    let canonical_dir = relative.map_or_else(|| root.canonical.clone(), |r| root.canonical.join(r));
    listing
        .by_stem
        .par_iter()
        .filter_map(|(_, group)| {
            let raw = group.iter().find(|n| is_raw(n));
            let image = group.iter().find(|n| is_image(n));
            let source = raw.or(image)?;
            let companion = if raw.is_some() { image.map(|n| dir.join(n)) } else { None };
            let sidecar = group.iter().find(|n| extension(n) == "xmp").map(|n| dir.join(n));
            let path = dir.join(source);
            let id = match &prefix {
                Some(prefix) => format!("{prefix}/{source}"),
                None => source.clone(),
            };
            let modified = modified_of(&path, sidecar.as_deref());
            let canonical_key = canonical_dir.join(source).to_string_lossy().into_owned();
            Some(PhotoFile { id, name: source.clone(), stem: stem(source), raw: raw.is_some(), path, sidecar, companion, canonical_key, modified })
        })
        .collect()
}

fn count_tree(dir: &Path) -> usize {
    let listing = list(dir);
    photo_count(&listing) + listing.folders.iter().map(|(_, path)| count_tree(path)).sum::<usize>()
}

/// Walks `dir` once, handing `found` each folder's photos, and returns how many it found; stops early, and returns
/// `None`, once `found` says no more are wanted.
fn walk_tree(root: &Root, dir: &Path, listing: Listing, found: &mut dyn FnMut(Vec<PhotoFile>) -> bool) -> Option<usize> {
    let photos = photos_of(root, dir, &listing);
    let mut count = photos.len();
    if !photos.is_empty() && !found(photos) {
        return None;
    }
    for (_, path) in listing.folders {
        count += walk_tree(root, &path, list(&path), found)?;
    }
    Some(count)
}

/// Scans `folder` in one pass, handing `found` each folder's photos as it reads them (the top folder's first), and
/// returns the folders directly inside it with how many photos each holds. Returns `None` if `found` stopped it.
pub fn scan(folder: &Path, recursive: bool, found: &mut dyn FnMut(Vec<PhotoFile>) -> bool) -> Option<Vec<SubfolderInfo>> {
    let root = Root::of(folder);
    let listing = list(folder);
    let top = photos_of(&root, folder, &listing);
    if !top.is_empty() && !found(top) {
        return None;
    }
    let mut subfolders = Vec::with_capacity(listing.folders.len());
    for (name, path) in listing.folders {
        let photo_count = if recursive { walk_tree(&root, &path, list(&path), found)? } else { count_tree(&path) };
        subfolders.push(SubfolderInfo { name, path, photo_count });
    }
    subfolders.sort_by_cached_key(|s| natural_key(&s.name));
    Some(subfolders)
}

fn sort_photos(photos: &mut [PhotoFile]) {
    photos.sort_by_cached_key(|p| natural_key(&p.id));
}

pub fn photos_in(folder: &Path) -> Vec<PhotoFile> {
    let root = Root::of(folder);
    let mut photos = photos_of(&root, folder, &list(folder));
    sort_photos(&mut photos);
    photos
}

pub fn photos_in_tree(root: &Path, recursive: bool) -> (Vec<PhotoFile>, Vec<SubfolderInfo>) {
    let mut photos = Vec::new();
    let subfolders = scan(root, recursive, &mut |batch| {
        photos.extend(batch);
        true
    })
    .unwrap_or_default();
    sort_photos(&mut photos);
    (photos, subfolders)
}

// why: the engines share each parsed stock, so a .cube's text (several MB) is read only when an engine first
// needs it and isn't kept
pub fn lut_text(id: &str) -> Result<String, String> {
    stocks::lut_text(id).map_err(|e| format!("{id}: {e}"))
}

pub fn ensure_luts(engine: &mut Engine, film: Option<&FilmSettings>) -> Result<(), String> {
    for id in film.map(FilmSettings::luts).unwrap_or_default() {
        if !engine.has_lut(&id) {
            engine.load_lut(&id, &lut_text(&id)?)?;
        }
    }
    Ok(())
}

static INDEX_ENGINES: LazyLock<Vec<Mutex<Engine>>> = LazyLock::new(|| (0..INDEXERS).map(|_| Mutex::new(Engine::new())).collect());

/// The engine that re-renders a thumbnail after an edit, holding the last photo it decoded for the next edit of it.
struct Refresher {
    engine: Engine,
    decoded: Option<cache::Key>,
}

const REFRESHED: &str = "refreshed";

static REFRESHER: LazyLock<Mutex<Refresher>> = LazyLock::new(|| Mutex::new(Refresher { engine: Engine::new(), decoded: None }));

pub fn release_idle_engines() {
    if let Ok(mut refresher) = REFRESHER.try_lock() {
        refresher.engine.release(REFRESHED);
        refresher.engine.clear_luts();
        refresher.decoded = None;
    }
    for slot in INDEX_ENGINES.iter() {
        if let Ok(mut engine) = slot.try_lock() {
            engine.clear_luts();
        }
    }
}

fn state_of(probed: &Probed, xmp: Option<&str>) -> Result<PhotoState, String> {
    match xmp {
        Some(xmp) => serde_json::from_str(&core::read_sidecar(&probed.facts_str(), xmp)?).map_err(|e| e.to_string()),
        None => Ok(PhotoState { settings: probed.defaults.clone(), rating: 0, flag: "none".into(), label: None, film: None }),
    }
}

/// Hash of everything in `state` that changes its thumbnail's pixels.
fn look_of(state: &PhotoState) -> u64 {
    let film = render_film(state.film().as_ref());
    cache::look(&state.settings.json(), film.as_ref(), THUMBNAIL_EDGE, THUMBNAIL_SOURCE)
}

fn view_of(film: Option<&FilmSettings>) -> String {
    let mut view = json!({"maxW": THUMBNAIL_EDGE, "maxH": THUMBNAIL_EDGE});
    if let Some(f) = film {
        view["film"] = f.to_value();
    }
    view.to_string()
}

struct Rendered {
    look: u64,
    image: Arc<RenderImage>,
}

fn finish(mut frame: core::Frame, state: &PhotoState, key: Option<&cache::Key>) -> Result<Rendered, String> {
    let look = look_of(state);
    let rgba = frame.take_rgba();
    if let Some(key) = key
        && let Some(jpeg) = cache::encode(frame.width, frame.height, &rgba)
    {
        cache::store_thumbnail(key, look, &jpeg);
    }
    let image = image_of(frame.width, frame.height, rgba).ok_or_else(|| "the thumbnail has no pixels".to_string())?;
    Ok(Rendered { look, image })
}

// why: the engine is locked here, outside the thumbnail pool, and only its decode and render run in the pool; a pool
// thread that waited on a lock held by a render it is helping would deadlock the pool. A folder's first index is
// what the user is waiting on, so it runs user-initiated on every core (edits, user-interactive, still come first)
fn index_render(slot: usize, file: &PhotoFile, probed: &Probed, state: &PhotoState) -> Result<Rendered, String> {
    let _zone = crate::profile::zone!("thumbnail index", slot);
    let bytes = std::fs::read(&file.path).map_err(|e| e.to_string())?;
    let film = render_film(state.film().as_ref());
    let mut engine = INDEX_ENGINES[slot % INDEXERS].lock().map_err(|e| e.to_string())?;
    let engine = &mut *engine;
    ensure_luts(engine, film.as_ref())?;
    let view = view_of(film.as_ref());
    let frame = crate::perf::initiated(|| {
        engine.load_vec("scratch", &probed.facts_str(), bytes, THUMBNAIL_SOURCE)?;
        engine.render_develop("scratch", &state.settings, &view)
    });
    engine.release("scratch");
    let out = finish(frame?, state, cache::key(&file.path).as_ref());
    crate::perf::collect_current_thread();
    out
}

// why: a refresh after an edit runs at utility QoS on the efficiency cores so it never slows the next edit, and
// keeps the photo decoded because the next edit is most likely to the same photo
fn refresh_render(path: &Path, probed: &Probed, state: &PhotoState) -> Result<Rendered, String> {
    let _zone = crate::profile::zone!("thumbnail refresh");
    let key = cache::key(path);
    let film = render_film(state.film().as_ref());
    let mut refresher = REFRESHER.lock().map_err(|e| e.to_string())?;
    let Refresher { engine, decoded } = &mut *refresher;
    ensure_luts(engine, film.as_ref())?;
    let view = view_of(film.as_ref());
    let reuse = key.is_some() && *decoded == key && engine.has(REFRESHED);
    let frame = crate::perf::background(|| {
        if !reuse {
            let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
            engine.load_vec(REFRESHED, &probed.facts_str(), bytes, THUMBNAIL_SOURCE)?;
        }
        let rendered = engine.render_develop(REFRESHED, &state.settings, &view);
        engine.forget_views(REFRESHED);
        rendered
    });
    *decoded = if frame.is_ok() { key } else { None };
    let out = finish(frame?, state, key.as_ref());
    crate::perf::collect_current_thread();
    out
}

/// The film thumbnail of a photo rendered on a fresh engine, bypassing every cache, as RGBA.
pub fn fresh_thumbnail(path: &Path, probed: &Probed, state: &PhotoState) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let film = render_film(state.film().as_ref());
    let mut engine = Engine::new();
    ensure_luts(&mut engine, film.as_ref())?;
    engine.load_vec("fresh", &probed.facts_str(), bytes, THUMBNAIL_SOURCE)?;
    Ok(engine.render_develop("fresh", &state.settings, &view_of(film.as_ref()))?.take_rgba())
}

/// What the disk cache already knows about a photo: its probe, and whether its film thumbnail matches its look.
struct Known {
    probed: Probed,
    state: PhotoState,
    film: Option<u64>,
}

fn cached_probe(key: Option<&cache::Key>) -> Option<Probe> {
    Probe::read(&cache::probe(key?)?).ok()
}

/// The photo's state as its sidecar says now, else as the camera's XMP packet does.
fn restate(file: &PhotoFile, probed: &Probed) -> Result<PhotoState, String> {
    let xmp = sidecar_text(file).or_else(|| probed.embeds_xmp.then(|| embedded_xmp(file)).flatten());
    state_of(probed, xmp.as_deref())
}

fn embedded_xmp(file: &PhotoFile) -> Option<String> {
    let probe = match cached_probe(cache::key(&file.path).as_ref()) {
        Some(probe) => probe,
        None => Probe::read(&core::probe_of_file(&file.path).ok()?).ok()?,
    };
    probe.embedded_xmp
}

fn sidecar_text(file: &PhotoFile) -> Option<String> {
    file.sidecar.as_ref().and_then(|p| std::fs::read_to_string(p).ok())
}

/// The stamps of a photo and its sidecar, taken before either is read so a change made while reading is caught on
/// the next open.
#[derive(Clone, Copy)]
struct Seen {
    photo: cache::Stamp,
    sidecar: Option<cache::Stamp>,
    sidecar_missing: bool,
}

impl Seen {
    fn of(file: &PhotoFile) -> Option<Seen> {
        let photo = cache::stamp(&file.path)?;
        let sidecar = file.sidecar.as_deref().and_then(cache::stamp);
        Some(Seen { photo, sidecar, sidecar_missing: file.sidecar.is_some() && sidecar.is_none() })
    }

    fn remembered(&self, manifest: &SharedManifest, id: &str) -> Option<cache::ManifestEntry> {
        read(manifest).entry(id).filter(|e| e.photo == self.photo).cloned()
    }

    /// The manifest entry for what was read: the probe, the state when it came from a sidecar or the camera's XMP,
    /// and the look of the thumbnail on disk.
    fn entry(&self, probe: Arc<str>, probed: &Probed, state: &PhotoState, look: Option<u64>) -> cache::ManifestEntry {
        let state_read = (self.sidecar.is_some() || probed.embeds_xmp) && !self.sidecar_missing;
        let state = state_read.then(|| serde_json::to_string(state).ok()).flatten().map(Arc::from);
        cache::ManifestEntry { photo: self.photo, sidecar: self.sidecar, probe, state, look }
    }
}

fn known(file: &PhotoFile, manifest: &SharedManifest) -> Option<Known> {
    let seen = Seen::of(file)?;
    let key = cache::Key::of(&file.path, seen.photo);
    let remembered = seen.remembered(manifest, &file.id);
    let probe_json: Arc<str> = match &remembered {
        Some(entry) => entry.probe.clone(),
        None => Arc::from(cache::probe(&key)?),
    };
    let probe = Probe::read(&probe_json).ok()?;
    let kept_state = remembered.as_ref().filter(|e| e.sidecar == seen.sidecar && !seen.sidecar_missing).and_then(|e| e.state.as_deref());
    let (probed, state) = match kept_state.and_then(|json| serde_json::from_str::<PhotoState>(json).ok()) {
        Some(state) => (probe.split().0, state),
        None => probe.kept(sidecar_text(file).as_deref()).ok()?,
    };
    let look = look_of(&state);
    let film = match remembered.as_ref().and_then(|e| e.look) {
        Some(remembered_look) if remembered_look == look => Some(look),
        _ => (cache::thumbnail_look(&key) == Some(look)).then_some(look),
    };
    let fresh = seen.entry(probe_json, &probed, &state, film);
    if remembered.as_ref() != Some(&fresh) {
        write(manifest).remember(&file.id, fresh);
    }
    Some(Known { probed, state, film })
}

fn probe_file(file: &PhotoFile, manifest: &SharedManifest) -> Result<(Probed, PhotoState), String> {
    let seen = Seen::of(file);
    let key = seen.map(|s| cache::Key::of(&file.path, s.photo));
    let json = match key.as_ref().and_then(cache::probe) {
        Some(json) => json,
        None => {
            let json = core::probe_of_file(&file.path)?;
            if let Some(key) = &key {
                cache::store_probe(key, &json);
            }
            json
        }
    };
    let (probed, state) = Probe::read(&json)?.kept(sidecar_text(file).as_deref())?;
    if let Some(seen) = seen {
        write(manifest).remember(&file.id, seen.entry(Arc::from(json), &probed, &state, None));
    }
    Ok((probed, state))
}

struct RenderJob {
    id: String,
    file: PhotoFile,
    probed: Probed,
    state: PhotoState,
}

fn apply_patch(state: &mut PhotoState, patch: Patch) -> bool {
    match patch {
        Patch::Flag(flag) => {
            state.flag = flag;
            false
        }
        Patch::Rating(rating) => {
            state.rating = rating;
            false
        }
        Patch::Label(label) => {
            state.label = label;
            false
        }
        Patch::Replace { settings, film } => {
            let changed = state.settings != settings || state.film != film;
            state.settings = settings;
            state.film = film;
            changed
        }
        Patch::Merge { partial, film } => {
            let next_settings = Settings::from(core::apply_profile_to(&state.settings, &partial, 1.0));
            let next_film = match film {
                Some(f) => f,
                None => state.film.clone(),
            };
            let changed = state.settings != next_settings || state.film != next_film;
            state.settings = next_settings;
            state.film = next_film;
            changed
        }
    }
}

impl Library {
    pub fn new() -> Library {
        Library {
            folder: None,
            include_subfolders: crate::preferences::config().include_subfolders,
            subfolders: Vec::new(),
            photos: Vec::new(),
            saving: Saving::Idle,
            save_error: None,
            generation: 0,
            writing: HashMap::new(),
            write_queue: VecDeque::new(),
            active_writes: 0,
            unsaved: HashMap::new(),
            writes: 0,
            disk: Disk::default(),
            failed: HashSet::new(),
            pending_patches: HashMap::new(),
            export_ignores: Arc::new(Mutex::new(HashMap::new())),
            watcher: None,
            watcher_task: None,
            reconciling: false,
            reconcile_again: false,
            reconcile_paths: Vec::new(),
            external_reloads: HashMap::new(),
            external_seq: 0,
            by_id: HashMap::new(),
            structure_revision: 0,
            asset_revision: 0,
            scanning: false,
            priority: None,
            pictures: Pictures::default(),
            loading: HashSet::new(),
            previewless: HashSet::new(),
            unrendered: VecDeque::new(),
            rendering: HashSet::new(),
            busy_slots: 0,
            probe_queue: VecDeque::new(),
            probers: 0,
            unknown: HashSet::new(),
            refreshing: HashMap::new(),
            notifying: false,
            previews: 0,
            manifest: SharedManifest::default(),
            manifest_pending: false,
        }
    }

    pub fn record(&self, id: &str) -> Option<&PhotoRecord> {
        self.photos.get(*self.by_id.get(id)?)
    }

    pub fn record_by_path(&self, path: &Path) -> Option<&PhotoRecord> {
        let key = canonical_key_of(path);
        self.photos.iter().find(|r| r.file.canonical_key == key || r.file.path == path)
    }

    fn record_mut(&mut self, id: &str) -> Option<&mut PhotoRecord> {
        self.structure_revision += 1;
        self.photos.get_mut(*self.by_id.get(id)?)
    }

    fn asset_mut(&mut self, id: &str) -> Option<&mut PhotoRecord> {
        self.asset_revision += 1;
        self.photos.get_mut(*self.by_id.get(id)?)
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    /// Changes whenever what decides the grid's grouping, filtering or order may have: the photos in the folder,
    /// their facts, ratings, flags, labels, edits or edit times.
    pub fn structure_revision(&self) -> u64 {
        self.structure_revision
    }

    /// Changes whenever a photo's thumbnail or saved sidecar changes, which redraws a tile but never moves one.
    pub fn asset_revision(&self) -> u64 {
        self.asset_revision
    }

    /// Whether the open folder is still being read, so more photos may yet arrive.
    pub fn scanning(&self) -> bool {
        self.scanning
    }

    /// Whether the open folder has been read and every photo in it probed and given a thumbnail or an error.
    pub fn indexed(&self) -> bool {
        !self.scanning && self.photos.iter().all(PhotoRecord::indexed)
    }

    pub fn picture(&self, id: &str) -> Option<&Picture> {
        self.pictures.get(id)
    }

    pub fn previews_shown(&self) -> usize {
        self.previews
    }

    pub fn begin_frame(&mut self) {
        self.pictures.begin_frame();
    }

    pub fn trim_pictures(&mut self, max_bytes: usize, cx: &mut Context<Library>) {
        self.pictures.trim(max_bytes, cx);
    }

    pub fn want<'a>(&mut self, ids: impl IntoIterator<Item = &'a String>, cx: &mut Context<Library>) {
        for id in ids {
            self.pictures.want(id);
        }
        self.load_pictures(cx);
    }

    pub fn ignore_export_path(&self, path: PathBuf) {
        if let Ok(mut map) = self.export_ignores.lock() {
            let now = Instant::now();
            map.retain(|_, at| now.duration_since(*at) <= EXPORT_IGNORE_TTL);
            map.insert(path, now);
        }
    }

    pub fn export_ignore_handle(&self) -> Arc<Mutex<HashMap<PathBuf, Instant>>> {
        self.export_ignores.clone()
    }

    fn is_export_ignored(&self, path: &Path) -> bool {
        let Ok(mut map) = self.export_ignores.lock() else { return false };
        let now = Instant::now();
        map.retain(|_, at| now.duration_since(*at) <= EXPORT_IGNORE_TTL);
        map.contains_key(path)
    }

    fn notify_soon(&mut self, cx: &mut Context<Library>) {
        if self.notifying {
            return;
        }
        self.notifying = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTIFY_EVERY).await;
            let _ = this.update(cx, |library, cx| {
                library.notifying = false;
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_include_subfolders(&mut self, include: bool, cx: &mut Context<Library>) {
        if self.include_subfolders == include {
            return;
        }
        self.include_subfolders = include;
        crate::preferences::update_config(|c| c.include_subfolders = include);
        if let Some(folder) = self.folder.clone() {
            self.open_with_priority(folder, None, cx);
        }
    }

    pub fn open(&mut self, folder: PathBuf, cx: &mut Context<Library>) {
        self.open_with_priority(folder, None, cx);
    }

    pub fn open_with_priority(&mut self, folder: PathBuf, priority: Option<String>, cx: &mut Context<Library>) {
        if let Some(changes) = self.manifest_changes() {
            cx.background_spawn(async move { changes.save() }).detach();
        }
        self.generation += 1;
        let run = self.generation;
        self.watcher = None;
        self.watcher_task = None;
        self.reconciling = false;
        self.reconcile_again = false;
        self.reconcile_paths.clear();
        self.external_reloads.clear();
        self.pictures.clear(cx);
        release_idle_engines();
        self.loading.clear();
        self.previewless.clear();
        self.unrendered.clear();
        self.rendering.clear();
        self.refreshing.clear();
        self.pending_patches.clear();
        self.probe_queue.clear();
        self.probers = 0;
        self.unknown.clear();
        self.busy_slots = 0;
        self.subfolders.clear();
        self.photos.clear();
        self.by_id.clear();
        self.structure_revision += 1;
        self.folder = Some(folder.clone());
        self.saving = Saving::Idle;
        self.failed.clear();
        self.manifest = SharedManifest::default();
        self.manifest_pending = false;
        self.scanning = true;
        self.priority = priority;
        cache::prune();
        self.start_watcher(folder.clone(), run, cx);
        self.scan_folder(folder, run, cx);
        cx.notify();
    }

    // why: a big folder tree takes seconds to read; read on a background thread, each folder's photos show up as soon
    // as it's read instead of the window freezing until the whole tree is
    fn scan_folder(&mut self, folder: PathBuf, run: usize, cx: &mut Context<Library>) {
        let recursive = self.include_subfolders;
        let manifest = self.manifest.clone();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Scanned>();
        cx.background_spawn(async move {
            *write(&manifest) = cache::Manifest::open(&folder, recursive);
            let subfolders = scan(&folder, recursive, &mut |batch| tx.unbounded_send(Scanned::Photos(batch)).is_ok());
            if let Some(subfolders) = subfolders {
                let _ = tx.unbounded_send(Scanned::Subfolders(subfolders));
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut arrived = vec![first];
                while let Ok(more) = rx.try_recv() {
                    arrived.push(more);
                }
                let alive = this.update(cx, |library, cx| {
                    if library.generation != run {
                        return false;
                    }
                    library.adopt(arrived, run, cx);
                    true
                });
                if !alive.unwrap_or(false) {
                    return;
                }
            }
            let _ = this.update(cx, |library, cx| {
                if library.generation == run {
                    library.scanned(run, cx);
                }
            });
        })
        .detach();
    }

    fn adopt(&mut self, arrived: Vec<Scanned>, run: usize, cx: &mut Context<Library>) {
        let mut files = Vec::new();
        for scanned in arrived {
            match scanned {
                Scanned::Photos(batch) => files.extend(batch.into_iter().filter(|f| !self.by_id.contains_key(&f.id))),
                Scanned::Subfolders(subfolders) => self.subfolders = subfolders,
            }
        }
        if !files.is_empty() {
            self.photos.extend(files.iter().cloned().map(PhotoRecord::of));
            self.photos.sort_by_cached_key(|r| natural_key(&r.file.id));
            self.reindex();
            self.structure_revision += 1;
            self.index(files, run, cx);
        }
        cx.notify();
    }

    fn scanned(&mut self, run: usize, cx: &mut Context<Library>) {
        self.scanning = false;
        self.priority = None;
        self.structure_revision += 1;
        if self.reconcile_again || !self.reconcile_paths.is_empty() {
            self.trigger_reconcile(run, cx);
        }
        cx.notify();
    }

    fn reindex(&mut self) {
        self.by_id = self.photos.iter().enumerate().map(|(at, r)| (r.file.id.clone(), at)).collect();
    }

    /// Learns what the cache already knows of `files`, probes the rest, and renders their thumbnails; the photo the
    /// folder was opened for goes first.
    fn index(&mut self, files: Vec<PhotoFile>, run: usize, cx: &mut Context<Library>) {
        self.unknown.extend(files.iter().map(|f| f.id.clone()));
        let mut rest = files;
        let first = self.priority.as_ref().and_then(|id| rest.iter().position(|f| &f.id == id));
        if let Some(at) = first {
            self.priority = None;
            self.index_first(rest.remove(at), run, cx);
        }
        if rest.is_empty() {
            return;
        }
        let manifest = self.manifest.clone();
        cx.spawn(async move |this, cx| {
            let looked = cx
                .background_spawn(async move {
                    crate::perf::initiated(|| {
                        use rayon::prelude::*;
                        rest.into_par_iter().map(|file| {
                            let hit = known(&file, &manifest);
                            (file, hit)
                        }).collect::<Vec<_>>()
                    })
                })
                .await;
            let _ = this.update(cx, |library, cx| {
                if library.generation != run {
                    return;
                }
                let mut unprobed = Vec::new();
                for (file, hit) in looked {
                    library.unknown.remove(&file.id);
                    match hit {
                        Some(hit) => library.learn(&file.id, hit.probed, hit.state, hit.film, cx),
                        None => unprobed.push(file),
                    }
                }
                cx.notify();
                library.probe_all(unprobed, run, cx);
                library.render_all(run, cx);
                library.load_pictures(cx);
                library.save_manifest_soon(run, cx);
            });
        })
        .detach();
    }

    fn index_first(&mut self, file: PhotoFile, run: usize, cx: &mut Context<Library>) {
        let manifest = self.manifest.clone();
        cx.spawn(async move |this, cx| {
            let id = file.id.clone();
            let res = cx
                .background_spawn(async move {
                    crate::perf::decode(|| match known(&file, &manifest) {
                        Some(hit) => Ok((hit.probed, hit.state, hit.film)),
                        None => probe_file(&file, &manifest).map(|(p, s)| (p, s, None)),
                    })
                })
                .await;
            let _ = this.update(cx, |library, cx| {
                if library.generation != run {
                    return;
                }
                library.unknown.remove(&id);
                match res {
                    Ok((probed, state, film)) => {
                        library.learn(&id, probed, state, film, cx);
                        library.render_all(run, cx);
                        library.load_pictures(cx);
                    }
                    Err(e) => library.fail(&id, e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_watcher(&mut self, folder: PathBuf, run: usize, cx: &mut Context<Library>) {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Vec<PathBuf>>();
        let watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if let Ok(event) = res
                && !event.paths.is_empty()
            {
                let _ = tx.unbounded_send(event.paths);
            }
        });
        let Ok(mut watcher) = watcher else { return };
        let mode = if self.include_subfolders { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
        if watcher.watch(&folder, mode).is_err() {
            return;
        }
        self.watcher = Some(watcher);
        self.watcher_task = Some(cx.spawn(async move |this, cx| {
            let mut batch: Vec<PathBuf> = Vec::new();
            while let Some(paths) = rx.next().await {
                batch.extend(paths);
                cx.background_executor().timer(WATCH_DEBOUNCE).await;
                while let Ok(more) = rx.try_recv() {
                    batch.extend(more);
                }
                let paths = std::mem::take(&mut batch);
                let alive = this.update(cx, |library, cx| {
                    if library.generation != run {
                        return false;
                    }
                    library.on_fs_events(paths, run, cx);
                    true
                });
                if !alive.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    fn on_fs_events(&mut self, paths: Vec<PathBuf>, run: usize, cx: &mut Context<Library>) {
        let relevant: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| {
                if self.is_export_ignored(p) {
                    return false;
                }
                if p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                    return false;
                }
                if extension(&p.to_string_lossy()) == "xmp"
                    && let Ok(bytes) = std::fs::read(p)
                    && self.disk.is_self_write(p, &bytes)
                {
                    return false;
                }
                true
            })
            .collect();
        if relevant.is_empty() {
            return;
        }
        self.reconcile_paths.extend(relevant);
        if self.reconciling || self.scanning {
            self.reconcile_again = true;
            return;
        }
        self.trigger_reconcile(run, cx);
    }

    pub fn reconcile_now(&mut self, cx: &mut Context<Library>) {
        let run = self.generation;
        if self.folder.is_none() {
            return;
        }
        if self.reconciling || self.scanning {
            self.reconcile_again = true;
            return;
        }
        self.trigger_reconcile(run, cx);
    }

    fn trigger_reconcile(&mut self, run: usize, cx: &mut Context<Library>) {
        let Some(folder) = self.folder.clone() else { return };
        let recursive = self.include_subfolders;
        let touched = std::mem::take(&mut self.reconcile_paths);
        self.reconciling = true;
        self.reconcile_again = false;
        cx.spawn(async move |this, cx| {
            let scanned = cx.background_spawn(async move { photos_in_tree(&folder, recursive) }).await;
            let _ = this.update(cx, |library, cx| {
                if library.generation != run {
                    return;
                }
                library.apply_reconcile(scanned.0, scanned.1, touched, run, cx);
                library.reconciling = false;
                if library.reconcile_again {
                    library.reconcile_again = false;
                    library.trigger_reconcile(run, cx);
                }
            });
        })
        .detach();
    }

    fn apply_reconcile(&mut self, fresh_files: Vec<PhotoFile>, subfolders: Vec<SubfolderInfo>, touched: Vec<PathBuf>, run: usize, cx: &mut Context<Library>) {
        let mut changed = self.subfolders != subfolders;
        self.subfolders = subfolders;
        let touched_set: HashSet<PathBuf> = touched.into_iter().collect();
        let fresh_by_id: HashMap<String, PhotoFile> = fresh_files.iter().map(|f| (f.id.clone(), f.clone())).collect();

        let removed_ids: Vec<String> = self.photos.iter().filter(|r| !fresh_by_id.contains_key(&r.file.id)).map(|r| r.file.id.clone()).collect();
        if !removed_ids.is_empty() {
            let removed_set: HashSet<&str> = removed_ids.iter().map(String::as_str).collect();
            for id in &removed_ids {
                self.pictures.remove(id, cx);
                self.loading.remove(id);
                self.previewless.remove(id);
                self.rendering.remove(id);
                self.refreshing.remove(id);
                self.failed.remove(id);
                self.pending_patches.remove(id);
            }
            self.unrendered.retain(|id| !removed_set.contains(id.as_str()));
            self.photos.retain(|r| !removed_set.contains(r.file.id.as_str()));
            changed = true;
        }

        let mut existing: HashMap<String, PhotoRecord> = self.photos.drain(..).map(|r| (r.file.id.clone(), r)).collect();
        let mut added_files = Vec::new();
        let mut external_sidecars = Vec::new();
        for file in fresh_files {
            if let Some(mut record) = existing.remove(&file.id) {
                let sidecar_touched = file.sidecar.as_ref().is_some_and(|p| touched_set.contains(p))
                    || record.file.sidecar.as_ref().is_some_and(|p| touched_set.contains(p))
                    || record.file.sidecar != file.sidecar;
                record.file = file;
                if sidecar_touched && record.probed.is_some() && !self.writing.contains_key(&record.file.path) {
                    let target = record.file.sidecar.clone();
                    let is_writing = target.as_ref().is_some_and(|p| self.writing.contains_key(p) || self.unsaved.contains_key(p));
                    if !is_writing {
                        external_sidecars.push(record.file.id.clone());
                    }
                }
                self.photos.push(record);
            } else {
                added_files.push(file.clone());
                self.photos.push(PhotoRecord::of(file));
                changed = true;
            }
        }
        self.reindex();

        for id in external_sidecars {
            let Some(record) = self.record(&id) else { continue };
            let Some(probed) = record.probed.as_ref() else { continue };
            if let Ok(next_state) = restate(&record.file, probed)
                && record.state.as_ref() != Some(&next_state)
            {
                if let Some(rec) = self.record_mut(&id) {
                    rec.state = Some(next_state);
                    rec.film = None;
                }
                self.external_seq += 1;
                self.external_reloads.insert(id.clone(), self.external_seq);
                self.refresh_thumbnail(&id, cx);
                changed = true;
            }
        }

        if !added_files.is_empty() {
            self.index(added_files, run, cx);
        }

        if changed {
            self.structure_revision += 1;
            cx.notify();
        }
    }

    pub fn disk_fence(&self) -> DiskFence {
        DiskFence(self.disk.clone())
    }

    pub fn prepare_trash(&mut self, ids: &[String]) -> Vec<TrashPlan> {
        let mut plans = Vec::new();
        for id in ids {
            let target = self.target(id);
            if let Some(target) = &target {
                self.disk.tombstone(target);
                self.unsaved.remove(target);
                self.writing.remove(target);
                self.write_queue.retain(|w| &w.target != target);
            }
            self.failed.remove(id);
            if let Some(record) = self.record(id) {
                let sidecar = record.file.sidecar.clone().or(target);
                plans.push(TrashPlan {
                    id: id.clone(),
                    path: record.file.path.clone(),
                    companion: record.file.companion.clone(),
                    sidecar,
                });
            }
        }
        if self.failed.is_empty() {
            self.save_error = None;
        }
        if self.writing.is_empty() && self.saving != Saving::Idle {
            self.saving = if self.failed.is_empty() { Saving::Saved } else { Saving::Failed };
        }
        plans
    }

    pub fn commit_trash(&mut self, ids: &[String], cx: &mut Context<Library>) {
        if ids.is_empty() {
            return;
        }
        let set: HashSet<&str> = ids.iter().map(String::as_str).collect();
        for id in ids {
            self.pictures.remove(id, cx);
            self.loading.remove(id);
            self.previewless.remove(id);
            self.rendering.remove(id);
            self.refreshing.remove(id);
            self.failed.remove(id);
            self.pending_patches.remove(id);
        }
        if self.failed.is_empty() {
            self.save_error = None;
        }
        if self.writing.is_empty() && self.saving != Saving::Idle {
            self.saving = if self.failed.is_empty() { Saving::Saved } else { Saving::Failed };
        }
        self.unrendered.retain(|id| !set.contains(id.as_str()));
        self.photos.retain(|r| !set.contains(r.file.id.as_str()));
        self.reindex();
        self.structure_revision += 1;
        cx.notify();
    }

    pub fn restore_trashed(&mut self, restored: &[TrashedPhoto], cx: &mut Context<Library>) {
        for item in restored {
            if let Some((_, original_sidecar)) = &item.sidecar {
                self.disk.untombstone(original_sidecar);
            } else {
                let default_sidecar = item.original_path.with_extension("xmp");
                self.disk.untombstone(&default_sidecar);
            }
        }
        self.reconcile_now(cx);
    }

    pub fn untombstone_plans(&self, plans: &[TrashPlan]) {
        for plan in plans {
            if let Some(sidecar) = &plan.sidecar {
                self.disk.untombstone(sidecar);
            } else {
                self.disk.untombstone(&plan.path.with_extension("xmp"));
            }
        }
    }

    pub fn reload_luts(&mut self, cx: &mut Context<Library>) {
        release_idle_engines();
        let mut invalidated = Vec::new();
        for record in &mut self.photos {
            if record.probed.is_some() && record.state.as_ref().and_then(PhotoState::film).is_some_and(|f| f.is_on()) {
                record.film = None;
                invalidated.push(record.file.id.clone());
            }
        }
        for id in invalidated {
            self.pictures.remove(&id, cx);
            self.unrendered.push_back(id);
        }
        if !self.unrendered.is_empty() {
            self.asset_revision += 1;
            self.render_all(self.generation, cx);
            self.load_pictures(cx);
            cx.notify();
        }
    }

    pub fn invalidate_all_thumbnails(&mut self, cx: &mut Context<Library>) {
        self.pictures.clear(cx);
        self.unrendered.clear();
        self.loading.clear();
        self.previewless.clear();
        for record in &mut self.photos {
            record.film = None;
            if record.probed.is_some() && record.error.is_none() {
                self.unrendered.push_back(record.file.id.clone());
            }
        }
        self.asset_revision += 1;
        self.render_all(self.generation, cx);
        self.load_pictures(cx);
        cx.notify();
    }

    fn learn(&mut self, id: &str, probed: Probed, mut state: PhotoState, mut film: Option<u64>, cx: &mut Context<Library>) {
        let pending = self.pending_patches.remove(id);
        let mut pixels_changed = false;
        let had_pending = pending.is_some();
        if let Some(patches) = pending {
            for patch in patches {
                pixels_changed |= apply_patch(&mut state, patch);
            }
            if pixels_changed {
                film = None;
            }
        }
        let Some(record) = self.record_mut(id) else { return };
        record.probed = Some(probed);
        record.state = Some(state.clone());
        record.film = film;
        let edited = record.is_edited();
        match film {
            Some(_) => {}
            None if edited => self.unrendered.push_front(id.to_string()),
            None => self.unrendered.push_back(id.to_string()),
        }
        if had_pending {
            self.write(id, state, pixels_changed, cx);
        }
    }

    fn fail(&mut self, id: &str, error: String) {
        self.pending_patches.remove(id);
        if let Some(record) = self.record_mut(id) {
            record.error = Some(error);
        }
    }

    fn probe_all(&mut self, files: Vec<PhotoFile>, run: usize, cx: &mut Context<Library>) {
        self.probe_queue.extend(files);
        while self.probers < PROBERS && !self.probe_queue.is_empty() {
            self.probers += 1;
            cx.spawn(async move |this, cx| {
                loop {
                    let next = this.update(cx, |library, _| (library.generation == run).then(|| library.next_probe()).flatten());
                    let Ok(Some(file)) = next else { break };
                    let id = file.id.clone();
                    let manifest = this.read_with(cx, |library, _| library.manifest.clone()).unwrap_or_default();
                    let result = cx.background_spawn(async move { crate::perf::initiated(|| probe_file(&file, &manifest)) }).await;
                    let _ = this.update(cx, |library, cx| {
                        if library.generation != run {
                            return;
                        }
                        match result {
                            Ok((probed, state)) => {
                                library.learn(&id, probed, state, None, cx);
                                library.render_all(run, cx);
                            }
                            Err(e) => library.fail(&id, e),
                        }
                        library.notify_soon(cx);
                    });
                }
                let _ = this.update(cx, |library, cx| {
                    if library.generation != run {
                        return;
                    }
                    library.probers -= 1;
                    if library.probers > 0 {
                        return;
                    }
                    library.save_manifest_soon(run, cx);
                    if !library.unrendered.is_empty() {
                        library.render_all(run, cx);
                    } else if library.busy_slots == 0 {
                        for slot in INDEX_ENGINES.iter() {
                            if let Ok(mut engine) = slot.try_lock() {
                                engine.clear_luts();
                            }
                        }
                        crate::perf::settle_soon();
                    }
                });
            })
            .detach();
        }
    }

    fn next_probe(&mut self) -> Option<PhotoFile> {
        let on_screen = self.probe_queue.iter().position(|f| self.pictures.is_wanted(&f.id));
        self.probe_queue.remove(on_screen.unwrap_or(0))
    }

    /// Redraws on the next frame when `id` is on screen; anything else waits to be drawn with its neighbours.
    fn publish(&mut self, id: &str, cx: &mut Context<Library>) {
        if self.pictures.is_wanted(id) {
            cx.notify();
        } else {
            self.notify_soon(cx);
        }
    }

    fn needs_render(&self, id: &str) -> bool {
        !self.rendering.contains(id) && self.record(id).is_some_and(|r| r.film.is_none() && r.error.is_none() && r.probed.is_some())
    }

    /// Whether a photo on screen with nothing to show is having its camera preview decoded, so its film thumbnail
    /// waits for that stand-in to be shown first.
    fn awaits_stand_in(&self, id: &str) -> bool {
        self.loading.contains(id) && self.pictures.get(id).is_none()
    }

    fn renderable(&self, id: &str) -> bool {
        self.needs_render(id) && !self.awaits_stand_in(id)
    }

    fn has_render_work(&self) -> bool {
        self.pictures.wanted().iter().chain(&self.unrendered).any(|id| self.renderable(id))
    }

    fn next_render(&mut self) -> Option<RenderJob> {
        let wanted = self.pictures.wanted().iter().map(String::as_str).find(|id| self.renderable(id));
        let id = match wanted {
            Some(id) => id.to_string(),
            None => self.next_unrendered()?,
        };
        let record = self.record(&id)?;
        let job = RenderJob { id: id.clone(), file: record.file.clone(), probed: record.probed.clone()?, state: record.state.clone()? };
        self.rendering.insert(id);
        Some(job)
    }

    fn next_unrendered(&mut self) -> Option<String> {
        let mut waiting = Vec::new();
        let next = loop {
            let Some(id) = self.unrendered.pop_front() else { break None };
            if self.awaits_stand_in(&id) {
                waiting.push(id);
            } else if self.needs_render(&id) {
                break Some(id);
            }
        };
        for id in waiting.into_iter().rev() {
            self.unrendered.push_front(id);
        }
        next
    }

    fn render_all(&mut self, run: usize, cx: &mut Context<Library>) {
        while let Some(slot) = (0..INDEXERS).find(|&s| (self.busy_slots & (1u8 << s)) == 0) {
            if !self.has_render_work() {
                break;
            }
            self.busy_slots |= 1u8 << slot;
            cx.spawn(async move |this, cx| {
                loop {
                    let next = this.update(cx, |library, _| (library.generation == run).then(|| library.next_render()));
                    let Ok(Some(Some(job))) = next else { break };
                    let id = job.id.clone();
                    let result = cx.background_spawn(async move { index_render(slot, &job.file, &job.probed, &job.state) }).await;
                    let _ = this.update(cx, |library, cx| {
                        if library.generation == run {
                            library.rendered(&id, result, cx);
                        }
                    });
                }
                let _ = this.update(cx, |library, cx| {
                    if library.generation != run {
                        return;
                    }
                    library.busy_slots &= !(1u8 << slot);
                    if library.has_render_work() {
                        library.render_all(run, cx);
                        return;
                    }
                    if !library.unrendered.is_empty() {
                        return;
                    }
                    // why: indexing decodes many photos; once the last indexer is done their LUTs and memory go back
                    if library.busy_slots == 0 && library.probers == 0 {
                        for slot in INDEX_ENGINES.iter() {
                            if let Ok(mut engine) = slot.try_lock() {
                                engine.clear_luts();
                            }
                        }
                        crate::perf::settle_soon();
                    }
                });
            })
            .detach();
        }
    }

    fn rendered(&mut self, id: &str, result: Result<Rendered, String>, cx: &mut Context<Library>) {
        self.rendering.remove(id);
        match result {
            Ok(rendered) if self.record(id).and_then(|r| r.state.as_ref()).map(look_of) == Some(rendered.look) => self.show_film(id, rendered, cx),
            Ok(_) if !self.refreshing.contains_key(id) => self.unrendered.push_back(id.to_string()),
            Ok(_) => {}
            Err(e) => self.fail(id, e),
        }
        self.publish(id, cx);
    }

    fn show_film(&mut self, id: &str, rendered: Rendered, cx: &mut Context<Library>) {
        if let Some(record) = self.asset_mut(id) {
            record.film = Some(rendered.look);
        }
        write(&self.manifest).remember_look(id, rendered.look);
        self.save_manifest_soon(self.generation, cx);
        if self.pictures.is_wanted(id) || self.pictures.get(id).is_some() {
            self.pictures.insert(id, Picture { image: rendered.image, film: Some(rendered.look) }, cx);
        }
    }

    fn next_picture(&self) -> Option<(String, Source)> {
        self.pictures.wanted().iter().filter(|id| !self.loading.contains(*id)).find_map(|id| {
            let record = self.record(id)?;
            let shown = self.pictures.get(id).map(|p| p.film);
            let path = record.file.path.clone();
            match record.film {
                Some(look) if shown != Some(Some(look)) => Some((id.clone(), Source::Film { path, look })),
                None if !self.unknown.contains(id) && shown.is_none() && record.error.is_none() && !self.previewless.contains(id) => Some((id.clone(), Source::Preview { path })),
                _ => None,
            }
        })
    }

    fn load_pictures(&mut self, cx: &mut Context<Library>) {
        while self.loading.len() < LOADERS {
            let Some((id, source)) = self.next_picture() else { break };
            self.loading.insert(id.clone());
            let run = self.generation;
            let film = match &source {
                Source::Film { look, .. } => Some(*look),
                Source::Preview { .. } => None,
            };
            cx.spawn(async move |this, cx| {
                let loaded = cx.background_spawn(async move { crate::perf::initiated(|| source.load(THUMBNAIL_EDGE)) }).await;
                let _ = this.update(cx, |library, cx| {
                    if library.generation != run {
                        return;
                    }
                    library.loading.remove(&id);
                    library.loaded(&id, film, loaded, cx);
                    library.load_pictures(cx);
                    if film.is_none() {
                        library.render_all(run, cx);
                    }
                });
            })
            .detach();
        }
    }

    fn loaded(&mut self, id: &str, film: Option<u64>, loaded: Option<Picture>, cx: &mut Context<Library>) {
        let current = self.record(id).and_then(|r| r.film);
        match (film, loaded) {
            (Some(look), Some(picture)) if current == Some(look) => self.pictures.insert(id, picture, cx),
            (Some(_), Some(_)) => return,
            (Some(look), None) if current == Some(look) => {
                if let Some(record) = self.asset_mut(id) {
                    record.film = None;
                }
                self.unrendered.push_front(id.to_string());
                self.render_all(self.generation, cx);
                return;
            }
            (Some(_), None) => return,
            (None, Some(picture)) if self.pictures.get(id).is_none() => {
                self.previews += 1;
                self.pictures.insert(id, picture, cx);
            }
            (None, Some(_)) => return,
            (None, None) => {
                self.previewless.insert(id.to_string());
                return;
            }
        }
        self.asset_revision += 1;
        self.publish(id, cx);
    }

    pub fn refresh_thumbnail(&mut self, id: &str, cx: &mut Context<Library>) {
        if let Some(again) = self.refreshing.get_mut(id) {
            *again = true;
            return;
        }
        let Some(record) = self.record(id) else { return };
        let (Some(probed), Some(state)) = (record.probed.clone(), record.state.clone()) else { return };
        let path = record.file.path.clone();
        let id = id.to_string();
        let run = self.generation;
        self.refreshing.insert(id.clone(), false);
        cx.spawn(async move |this, cx| {
            let made = cx.background_spawn(async move { refresh_render(&path, &probed, &state) }).await;
            let _ = this.update(cx, |library, cx| {
                if library.generation != run {
                    return;
                }
                let again = library.refreshing.remove(&id).unwrap_or(false);
                if let Ok(rendered) = made {
                    library.show_film(&id, rendered, cx);
                    cx.notify();
                }
                if again {
                    library.refresh_thumbnail(&id, cx);
                }
            });
        })
        .detach();
    }

    pub fn persist(&mut self, id: &str, state: PhotoState, cx: &mut Context<Library>) {
        self.write(id, state, true, cx);
    }

    pub fn apply_patch_to(&mut self, id: &str, patch: Patch, cx: &mut Context<Library>) {
        let Some(record) = self.record(id) else { return };
        if let Some(mut state) = record.state.clone() {
            let pixels = apply_patch(&mut state, patch);
            self.write(id, state, pixels, cx);
        } else if record.error.is_none() {
            self.pending_patches.entry(id.to_string()).or_default().push(patch);
        }
    }

    pub fn set_flag(&mut self, ids: &[String], flag: &str, cx: &mut Context<Library>) {
        for id in ids {
            let Some(record) = self.record(id) else { continue };
            if let Some(state) = record.state.clone() {
                if state.flag != flag {
                    self.write(id, PhotoState { flag: flag.to_string(), ..state }, false, cx);
                }
            } else if record.error.is_none() {
                self.pending_patches.entry(id.clone()).or_default().push(Patch::Flag(flag.to_string()));
            }
        }
        cx.notify();
    }

    pub fn set_rating(&mut self, ids: &[String], rating: u8, cx: &mut Context<Library>) {
        let rating = rating.min(5);
        for id in ids {
            let Some(record) = self.record(id) else { continue };
            if let Some(state) = record.state.clone() {
                if state.rating != rating {
                    self.write(id, PhotoState { rating, ..state }, false, cx);
                }
            } else if record.error.is_none() {
                self.pending_patches.entry(id.clone()).or_default().push(Patch::Rating(rating));
            }
        }
        cx.notify();
    }

    pub fn set_label(&mut self, ids: &[String], label: Option<String>, cx: &mut Context<Library>) {
        for id in ids {
            let Some(record) = self.record(id) else { continue };
            if let Some(state) = record.state.clone() {
                if state.label != label {
                    self.write(id, PhotoState { label: label.clone(), ..state }, false, cx);
                }
            } else if record.error.is_none() {
                self.pending_patches.entry(id.clone()).or_default().push(Patch::Label(label.clone()));
            }
        }
        cx.notify();
    }

    fn target(&self, id: &str) -> Option<PathBuf> {
        let record = self.record(id)?;
        let parent = record.file.path.parent()?;
        let name = record.file.sidecar.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| format!("{}.xmp", record.file.stem));
        Some(parent.join(name))
    }

    pub fn saved(&self, id: &str) -> Saving {
        match self.target(id) {
            None => Saving::Idle,
            Some(target) if self.writing.contains_key(&target) => Saving::Saving,
            Some(_) if self.failed.contains(id) => Saving::Failed,
            Some(_) => Saving::Saved,
        }
    }

    fn write(&mut self, id: &str, state: PhotoState, refresh: bool, cx: &mut Context<Library>) {
        let Some(target) = self.target(id) else { return };
        let run = self.generation;
        let Some(record) = self.record_mut(id) else { return };
        record.state = Some(state.clone());
        record.file.modified = Some(SystemTime::now());
        let Some(probed) = record.probed.as_ref() else { return };
        let facts = probed.facts_str().into_owned();
        self.writes += 1;
        let write = Write { id: id.to_string(), target, facts, state, refresh, order: self.writes, generation: run };
        self.unsaved.insert(write.target.clone(), write.clone());
        self.saving = Saving::Saving;
        if let Some(queued) = self.writing.get_mut(&write.target) {
            let refresh = write.refresh || queued.as_ref().is_some_and(|q| q.refresh);
            *queued = Some(Write { refresh, ..write });
            return;
        }
        self.writing.insert(write.target.clone(), None);
        self.write_queue.push_back(write);
        self.pump_writes(cx);
    }

    // why: quitting stops the app's tasks, so the writes still waiting or running are done here, on this thread
    pub fn save_now(&mut self) {
        self.write_queue.clear();
        for write in std::mem::take(&mut self.unsaved).into_values() {
            match self.disk.write(&write) {
                Ok(()) => {
                    self.failed.remove(&write.id);
                    if self.failed.is_empty() {
                        self.save_error = None;
                    }
                }
                Err(e) => {
                    eprintln!("saving {} on quit failed: {e}", write.target.display());
                    self.save_error = Some(e);
                    self.failed.insert(write.id.clone());
                }
            }
        }
        if let Some(changes) = self.manifest_changes() {
            changes.save();
        }
        crate::files::flush_writes();
    }

    /// What the folder's manifest learned since it was last saved, without photos that left the folder once the folder
    /// has been read in full.
    fn manifest_changes(&self) -> Option<cache::Manifest> {
        let mut manifest = write(&self.manifest);
        if !self.scanning {
            manifest.keep_only(|id| self.by_id.contains_key(id));
        }
        manifest.take_changes()
    }

    fn settled(&self) -> bool {
        !self.scanning && self.probers == 0 && self.busy_slots == 0
    }

    // why: a folder's first index learns thousands of photos in a burst; the manifest is written once that settles,
    // not once per photo
    fn save_manifest_soon(&mut self, run: usize, cx: &mut Context<Library>) {
        if self.manifest_pending {
            return;
        }
        self.manifest_pending = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(MANIFEST_SETTLE).await;
            let _ = this.update(cx, |library, cx| {
                if library.generation != run {
                    return;
                }
                library.manifest_pending = false;
                if !library.settled() {
                    library.save_manifest_soon(run, cx);
                } else if let Some(changes) = library.manifest_changes() {
                    cx.background_spawn(async move { changes.save() }).detach();
                }
            });
        })
        .detach();
    }

    /// Photos worth analysing on the Neural Engine while Browse sits idle, best first: picks and photos rated three
    /// stars or more, then the ones on screen; never rejects, photos not yet probed, or ones `analysed` already.
    pub fn idle_analysis_candidates(&self, limit: usize, analysed: impl Fn(&PhotoRecord) -> bool) -> Vec<&PhotoRecord> {
        let wanted = |r: &&PhotoRecord| r.analysable() && !analysed(r);
        let mut keepers: Vec<&PhotoRecord> = self.photos.iter().filter(|r| r.worth_analysing_first()).filter(wanted).collect();
        keepers.sort_by_key(|r| r.state.as_ref().map(|s| (s.flag != "pick", std::cmp::Reverse(s.rating))));
        let on_screen = self.pictures.wanted().iter().filter_map(|id| self.record(id)).filter(|r| !r.worth_analysing_first()).filter(wanted);
        keepers.into_iter().chain(on_screen).take(limit).collect()
    }

    fn pump_writes(&mut self, cx: &mut Context<Library>) {
        while self.active_writes < MAX_ACTIVE_WRITES {
            let Some(write) = self.write_queue.pop_front() else { break };
            self.active_writes += 1;
            self.start_write(write, cx);
        }
    }

    fn start_write(&mut self, write: Write, cx: &mut Context<Library>) {
        cx.spawn(async move |this, cx| {
            let written = {
                let (disk, write) = (this.read_with(cx, |l, _| l.disk.clone()).unwrap_or_default(), write.clone());
                cx.background_spawn(async move { disk.write(&write) }).await
            };
            let _ = this.update(cx, |library, cx| {
                library.active_writes = library.active_writes.saturating_sub(1);
                let here = library.generation == write.generation;
                let tombstoned = library.disk.is_tombstoned(&write.target);
                if !tombstoned {
                    match written {
                        Ok(()) => {
                            if library.unsaved.get(&write.target).is_some_and(|u| u.order <= write.order) {
                                library.unsaved.remove(&write.target);
                            }
                            library.failed.remove(&write.id);
                            if library.failed.is_empty() {
                                library.save_error = None;
                            }
                            if here && let Some(record) = library.asset_mut(&write.id) {
                                record.file.sidecar = Some(write.target.clone());
                            }
                        }
                        Err(e) => {
                            library.save_error = Some(e);
                            library.failed.insert(write.id.clone());
                        }
                    }
                    if write.refresh && here {
                        library.refresh_thumbnail(&write.id, cx);
                    }
                }
                match library.writing.remove(&write.target).flatten() {
                    Some(next) => {
                        library.writing.insert(next.target.clone(), None);
                        library.write_queue.push_back(next);
                    }
                    None if library.writing.is_empty() => {
                        library.saving = if !library.failed.is_empty() || library.save_error.is_some() { Saving::Failed } else { Saving::Saved };
                    }
                    None => {}
                }
                library.pump_writes(cx);
                library.notify_soon(cx);
            });
        })
        .detach();
    }
}

impl Default for Library {
    fn default() -> Self {
        Library::new()
    }
}

pub fn new_library(cx: &mut App) -> Entity<Library> {
    cx.new(|_| Library::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("filmlab-scan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["sub/deeper", "empty", ".hidden"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["a.dng", "a.jpg", "a.xmp", "b.jpg", ".c.jpg", "notes.txt", "sub/c.arw", "sub/c.xmp", "sub/deeper/d.png", ".hidden/e.jpg"] {
            std::fs::write(root.join(file), b"x").unwrap();
        }
        root
    }

    fn ids(photos: &[PhotoFile]) -> Vec<&str> {
        photos.iter().map(|p| p.id.as_str()).collect()
    }

    #[test]
    fn one_pass_finds_the_photos_and_counts_each_subfolder() {
        let root = tree("pass");
        let (photos, subfolders) = photos_in_tree(&root, true);
        assert_eq!(ids(&photos), ["a.dng", "b.jpg", "sub/c.arw", "sub/deeper/d.png"]);
        let counts: Vec<(&str, usize)> = subfolders.iter().map(|s| (s.name.as_str(), s.photo_count)).collect();
        assert_eq!(counts, [("empty", 0), ("sub", 2)]);
        let a = &photos[0];
        assert_eq!(a.companion.as_deref(), Some(root.join("a.jpg").as_path()));
        assert_eq!(a.sidecar.as_deref(), Some(root.join("a.xmp").as_path()));
        assert_eq!(photos[2].sidecar.as_deref(), Some(root.join("sub/c.xmp").as_path()));
        for photo in &photos {
            assert_eq!(photo.canonical_key, canonical_key_of(&photo.path), "{}", photo.id);
            assert!(photo.modified.is_some());
        }
        let (flat, flat_subfolders) = photos_in_tree(&root, false);
        assert_eq!(ids(&flat), ["a.dng", "b.jpg"]);
        assert_eq!(flat_subfolders, subfolders);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_reached_through_a_link_keys_its_photos_by_where_they_are() {
        let root = tree("link");
        let link = root.with_file_name(format!("{}-link", root.file_name().unwrap().to_string_lossy()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let (photos, _) = photos_in_tree(&link, true);
        assert!(photos.iter().all(|p| p.path.starts_with(&link)));
        for photo in &photos {
            assert_eq!(photo.canonical_key, canonical_key_of(&photo.path), "{}", photo.id);
        }
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_scan_hands_over_the_top_folder_first_and_stops_when_told() {
        let root = tree("stream");
        let mut batches: Vec<Vec<String>> = Vec::new();
        let subfolders = scan(&root, true, &mut |batch| {
            batches.push(batch.into_iter().map(|p| p.id).collect());
            true
        });
        assert_eq!(subfolders.map(|s| s.len()), Some(2));
        let mut first = batches[0].clone();
        first.sort();
        assert_eq!(first, ["a.dng", "b.jpg"]);
        assert_eq!(batches.len(), 3);
        let mut seen = 0;
        let stopped = scan(&root, true, &mut |_| {
            seen += 1;
            false
        });
        assert!(stopped.is_none());
        assert_eq!(seen, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn only_photo(dir: &Path) -> PhotoFile {
        photos_in(dir).pop().expect("one photo")
    }

    fn rated(file: &PhotoFile, probed: &Probed, state: &PhotoState, rating: u8) {
        let state = serde_json::to_string(&PhotoState { rating, ..state.clone() }).unwrap();
        let xmp = core::write_sidecar(&probed.facts_str(), &state, None).unwrap();
        std::fs::write(file.path.with_extension("xmp"), xmp).unwrap();
    }

    #[test]
    fn a_warm_reopen_answers_from_the_manifest_and_rereads_a_sidecar_changed_outside() {
        let dir = std::env::temp_dir().join(format!("filmlab-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        image::RgbImage::from_fn(48, 32, |x, y| image::Rgb([x as u8 * 5, y as u8 * 7, 90])).save(dir.join("a.png")).unwrap();
        let manifest = SharedManifest::default();
        let file = only_photo(&dir);
        let (probed, state) = probe_file(&file, &manifest).expect("probed");
        let loose_probe = cache::dir_path().unwrap().join(format!("{:016x}.probe", cache::key(&file.path).unwrap().raw()));
        std::fs::remove_file(&loose_probe).unwrap();
        assert_eq!(known(&file, &manifest).expect("answered by the manifest alone").state, state);

        rated(&file, &probed, &state, 4);
        let file = only_photo(&dir);
        let from_sidecar = known(&file, &manifest).expect("sidecar read").state;
        assert_eq!(from_sidecar.rating, 4);
        assert_eq!(known(&file, &manifest).unwrap().state, from_sidecar, "the kept state is the state the sidecar gave");
        let mut entry = read(&manifest).entry(&file.id).cloned().expect("entry");
        entry.state = Some(Arc::from(serde_json::to_string(&PhotoState { rating: 5, ..state.clone() }).unwrap()));
        write(&manifest).remember(&file.id, entry);
        assert_eq!(known(&file, &manifest).unwrap().state.rating, 5, "an unchanged sidecar is not read again");

        rated(&file, &probed, &state, 2);
        assert_eq!(known(&file, &manifest).unwrap().state.rating, 2, "a sidecar edited outside Filmlab is");
        image::RgbImage::new(40, 30).save(&file.path).unwrap();
        assert!(known(&file, &manifest).is_none(), "a changed photo is probed again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn graded(id: &str, rating: u8, flag: &str) -> PhotoRecord {
        let defaults = Settings::from(core::DevelopSettings::default());
        let path = PathBuf::from(format!("/{id}.dng"));
        let file = PhotoFile { id: id.into(), name: id.into(), stem: id.into(), raw: true, sidecar: None, companion: None, canonical_key: path.to_string_lossy().into(), path, modified: None };
        let probed = Probed { facts: json!({}), defaults: defaults.clone(), facts_json: Arc::from("{}"), embeds_xmp: false };
        PhotoRecord { probed: Some(probed), state: Some(PhotoState { settings: defaults, rating, flag: flag.into(), label: None, film: None }), ..PhotoRecord::of(file) }
    }

    #[test]
    fn idle_analysis_starts_with_picks_and_keepers_then_the_tiles_on_screen() {
        let mut library = Library::new();
        library.photos = vec![graded("a", 0, "none"), graded("b", 3, "none"), graded("c", 5, "reject"), graded("d", 1, "pick"), graded("e", 4, "none"), graded("f", 0, "none"), graded("g", 0, "none")];
        library.reindex();
        for id in ["g", "b", "a"] {
            library.pictures.want(id);
        }
        let ids = |records: Vec<&PhotoRecord>| records.iter().map(|r| r.file.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(library.idle_analysis_candidates(10, |_| false)), ["d", "e", "b", "g", "a"]);
        assert_eq!(ids(library.idle_analysis_candidates(3, |r| r.file.id == "e")), ["d", "b", "g"]);
    }

    #[test]
    fn a_new_thumbnail_redraws_tiles_without_regrouping_them() {
        let mut library = Library::new();
        library.photos = vec![PhotoRecord::of(PhotoFile {
            id: "a.dng".into(),
            name: "a.dng".into(),
            stem: "a".into(),
            raw: true,
            path: PathBuf::from("/a.dng"),
            sidecar: None,
            companion: None,
            canonical_key: "/a.dng".into(),
            modified: None,
        })];
        library.reindex();
        let (structure, asset) = (library.structure_revision(), library.asset_revision());
        if let Some(record) = library.asset_mut("a.dng") {
            record.film = Some(7);
        }
        assert_eq!(library.structure_revision(), structure);
        assert!(library.asset_revision() > asset);
        if let Some(record) = library.record_mut("a.dng") {
            record.error = Some("unreadable".into());
        }
        assert!(library.structure_revision() > structure);
    }
}
