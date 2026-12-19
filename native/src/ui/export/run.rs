use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::Instant;

use filmlab_engine::core::{self, CapturedExport, Decoded, Engine, OriginalMetadata, RenderedExport, Wanted};
use filmlab_engine::darkroom::{DepthMap, SceneSemantics};
use serde_json::{Value, json};

use crate::develop::Develop;
use crate::film::{FilmSettings, render_film};
use crate::library::{self, Library, PhotoRecord};
use crate::settings::Settings;

const KEY: &str = "export";
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub type IgnoreHandle = Arc<Mutex<HashMap<PathBuf, Instant>>>;

fn export_gate() -> &'static Mutex<()> {
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Jpeg,
    Png,
    Tiff,
}

pub const FORMATS: [Format; 3] = [Format::Jpeg, Format::Png, Format::Tiff];

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Jpeg => "JPEG",
            Format::Png => "PNG",
            Format::Tiff => "TIFF",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Format::Jpeg => "jpeg",
            Format::Png => "png",
            Format::Tiff => "tiff",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Format::Jpeg => "jpg",
            Format::Png => "png",
            Format::Tiff => "tif",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpace {
    #[default]
    Srgb,
    DisplayP3,
    AdobeRgb,
}

pub const COLOR_SPACES: [ColorSpace; 3] = [ColorSpace::Srgb, ColorSpace::DisplayP3, ColorSpace::AdobeRgb];

impl ColorSpace {
    pub fn label(self) -> &'static str {
        match self {
            ColorSpace::Srgb => "sRGB",
            ColorSpace::DisplayP3 => "Display P3",
            ColorSpace::AdobeRgb => "Adobe RGB",
        }
    }

    fn key(self) -> &'static str {
        match self {
            ColorSpace::Srgb => "srgb",
            ColorSpace::DisplayP3 => "displayP3",
            ColorSpace::AdobeRgb => "adobeRgb",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Sharpen {
    #[default]
    None,
    Screen,
    Matte,
    Glossy,
}

pub const SHARPENS: [Sharpen; 4] = [Sharpen::None, Sharpen::Screen, Sharpen::Matte, Sharpen::Glossy];

impl Sharpen {
    pub fn label(self) -> &'static str {
        match self {
            Sharpen::None => "Off",
            Sharpen::Screen => "Screen",
            Sharpen::Matte => "Matte",
            Sharpen::Glossy => "Glossy",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Sharpen::None => "none",
            Sharpen::Screen => "screen",
            Sharpen::Matte => "matte",
            Sharpen::Glossy => "glossy",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum SharpenAmount {
    Low,
    #[default]
    Standard,
    High,
}

pub const SHARPEN_AMOUNTS: [SharpenAmount; 3] = [SharpenAmount::Low, SharpenAmount::Standard, SharpenAmount::High];

impl SharpenAmount {
    pub fn label(self) -> &'static str {
        match self {
            SharpenAmount::Low => "Low",
            SharpenAmount::Standard => "Standard",
            SharpenAmount::High => "High",
        }
    }

    fn key(self) -> &'static str {
        match self {
            SharpenAmount::Low => "low",
            SharpenAmount::Standard => "standard",
            SharpenAmount::High => "high",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum MetadataMode {
    #[default]
    All,
    Copyright,
    None,
}

pub const METADATA_MODES: [MetadataMode; 3] = [MetadataMode::All, MetadataMode::Copyright, MetadataMode::None];

impl MetadataMode {
    pub fn label(self) -> &'static str {
        match self {
            MetadataMode::All => "All",
            MetadataMode::Copyright => "Copyright",
            MetadataMode::None => "None",
        }
    }

    fn key(self) -> &'static str {
        match self {
            MetadataMode::All => "all",
            MetadataMode::Copyright => "copyright",
            MetadataMode::None => "none",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
pub enum Destination {
    #[default]
    ExportsSubfolder,
    SameFolder,
    Custom(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Naming {
    #[default]
    Original,
    Suffix,
    DateSeq,
}

pub const NAMINGS: [Naming; 3] = [Naming::Original, Naming::Suffix, Naming::DateSeq];

impl Naming {
    pub fn label(self) -> &'static str {
        match self {
            Naming::Original => "Original",
            Naming::Suffix => "+ _export",
            Naming::DateSeq => "Date + #",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Conflict {
    #[default]
    Unique,
    Overwrite,
    Skip,
}

pub const CONFLICTS: [Conflict; 3] = [Conflict::Unique, Conflict::Overwrite, Conflict::Skip];

impl Conflict {
    pub fn label(self) -> &'static str {
        match self {
            Conflict::Unique => "Add number",
            Conflict::Overwrite => "Overwrite",
            Conflict::Skip => "Skip",
        }
    }
}

#[derive(Clone)]
pub struct Choices {
    pub format: Format,
    pub bit_depth: u8,
    pub long_edge: Option<u32>,
    pub quality: u32,
    pub color_space: ColorSpace,
    pub sharpen: Sharpen,
    pub sharpen_amount: SharpenAmount,
    pub metadata: MetadataMode,
    pub remove_location: bool,
    pub destination: Destination,
    pub naming: Naming,
    pub conflict: Conflict,
}

impl Default for Choices {
    fn default() -> Self {
        Choices {
            format: Format::Jpeg,
            bit_depth: 16,
            long_edge: None,
            quality: 90,
            color_space: ColorSpace::Srgb,
            sharpen: Sharpen::None,
            sharpen_amount: SharpenAmount::Standard,
            metadata: MetadataMode::All,
            remove_location: false,
            destination: Destination::ExportsSubfolder,
            naming: Naming::Original,
            conflict: Conflict::Unique,
        }
    }
}

impl Choices {
    fn options(&self) -> String {
        let mut options = json!({
            "format": self.format.key(),
            "quality": self.quality,
            "colorSpace": self.color_space.key(),
            "sharpen": self.sharpen.key(),
            "sharpenAmount": self.sharpen_amount.key(),
            "metadata": self.metadata.key(),
            "removeLocation": self.remove_location,
        });
        if matches!(self.format, Format::Png | Format::Tiff) {
            options["bitDepth"] = json!(if self.bit_depth == 8 { 8 } else { 16 });
        }
        if let Some(edge) = self.long_edge {
            options["resize"] = json!({"mode": "longEdge", "value": edge, "dontEnlarge": true});
        }
        options.to_string()
    }
}

#[derive(Clone)]
pub struct Job {
    pub name: String,
    pub stem: String,
    path: PathBuf,
    facts: String,
    defaults: Settings,
    settings: Settings,
    state: String,
    film: Option<FilmSettings>,
    loupe: Option<Loupe>,
}

/// The loupe's decode of the photo at the size its export decodes to.
#[derive(Clone)]
pub struct Loupe {
    engine: Arc<Mutex<Engine>>,
    key: String,
}

impl Loupe {
    pub fn decoded_and_original(&self) -> Option<(Decoded, Option<OriginalMetadata>)> {
        let guard = self.engine.lock().ok()?;
        let decoded = guard.decoded(&self.key)?;
        let original = guard.original(&self.key);
        Some((decoded, original))
    }
}

impl Job {
    pub fn loupe(&self) -> Option<&Loupe> {
        self.loupe.as_ref()
    }

    fn film_json(&self) -> String {
        self.film.as_ref().map_or(Value::Null, FilmSettings::to_value).to_string()
    }
}

pub fn job_of(record: &PhotoRecord) -> Result<Job, String> {
    let (Some(probed), Some(state)) = (&record.probed, &record.state) else {
        return Err("The photo hasn't finished loading. Wait a moment and try again.".into());
    };
    Ok(Job {
        name: record.file.name.clone(),
        stem: record.file.stem.clone(),
        path: record.file.path.clone(),
        facts: probed.facts.to_string(),
        defaults: probed.defaults.clone(),
        settings: state.settings.clone(),
        state: serde_json::to_string(state).map_err(|e| e.to_string())?,
        film: render_film(state.film().as_ref()),
        loupe: None,
    })
}

fn max_edge(job: &Job, choices: &Choices) -> Result<usize, String> {
    let plan: Value = serde_json::from_str(&core::export_plan(&job.facts, &job.state, &choices.options())?).map_err(|e| e.to_string())?;
    Ok(plan["maxEdge"].as_u64().unwrap_or(0) as usize)
}

// why: the photo open in Develop is usually already decoded at full size (about 300 MB for 24 MP), so its export
// shares that decode instead of making a second one
pub fn jobs_for(library: &Library, develop: &Develop, ids: &[String], choices: &Choices) -> Vec<(String, Result<Job, String>)> {
    let open = develop.photo_id.as_deref();
    let job = |id: &String| -> Result<Job, String> {
        let mut job = job_of(library.record(id).ok_or("The photo is no longer in the folder.")?)?;
        if open == Some(id.as_str()) {
            let loupe = max_edge(&job, choices).ok().and_then(|edge| develop.decode_at(id, edge));
            job.loupe = loupe.map(|(engine, key)| Loupe { engine, key });
        }
        Ok(job)
    };
    ids.iter().map(|id| (id.clone(), job(id))).collect()
}

fn register_ignore(ignores: Option<&IgnoreHandle>, path: &Path) {
    if let Some(handle) = ignores
        && let Ok(mut map) = handle.lock()
    {
        map.insert(path.to_path_buf(), Instant::now());
    }
}

fn write_output(
    folder: &Path,
    stem: &str,
    extension: &str,
    bytes: &[u8],
    conflict: Conflict,
    ignores: Option<&IgnoreHandle>,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(folder).map_err(|e| format!("Couldn't create {}: {e}", folder.display()))?;
    let direct = folder.join(format!("{stem}.{extension}"));
    match conflict {
        Conflict::Skip if direct.exists() => return Ok(direct),
        Conflict::Overwrite => {
            register_ignore(ignores, &direct);
            crate::files::write_replacing(&direct, bytes).map_err(|e| format!("Couldn't write {}: {e}", direct.display()))?;
            return Ok(direct);
        }
        Conflict::Unique | Conflict::Skip => {}
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = folder.join(format!(".filmlab-export-{}-{seq}.tmp", std::process::id()));
    crate::files::write_replacing(&staged, bytes).map_err(|e| format!("Couldn't write {}: {e}", staged.display()))?;
    let linked = link_unused_name(&staged, folder, stem, extension, ignores);
    let _ = std::fs::remove_file(&staged);
    linked
}

fn link_unused_name(staged: &Path, folder: &Path, stem: &str, extension: &str, ignores: Option<&IgnoreHandle>) -> Result<PathBuf, String> {
    for n in 1..1000 {
        let name = if n == 1 { format!("{stem}.{extension}") } else { format!("{stem} {n}.{extension}") };
        let path = folder.join(name);
        register_ignore(ignores, &path);
        match std::fs::hard_link(staged, &path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Couldn't write {}: {e}", path.display())),
        }
    }
    Err("Too many exports of this photo already exist.".into())
}

fn stem_for(job: &Job, naming: Naming, seq: usize) -> String {
    match naming {
        Naming::Original => job.stem.clone(),
        Naming::Suffix => format!("{}_export", job.stem),
        Naming::DateSeq => {
            let date = serde_json::from_str::<Value>(&job.facts)
                .ok()
                .and_then(|v| v["captured"].as_str().and_then(|s| s.get(0..10)).map(|d| d.replace('-', "")))
                .unwrap_or_else(|| "photo".into());
            format!("{date}-{seq:03}")
        }
    }
}

fn target_dir(job: &Job, destination: &Destination, folder_override: Option<&Path>) -> PathBuf {
    if let Some(dir) = folder_override {
        return dir.to_path_buf();
    }
    let parent = job.path.parent().unwrap_or(Path::new("."));
    match destination {
        Destination::ExportsSubfolder => parent.join("Exports"),
        Destination::SameFolder => parent.to_path_buf(),
        Destination::Custom(dir) => dir.clone(),
    }
}

const PREPARE_WORKERS: usize = 2;
const ENCODE_WORKERS: usize = 2;

struct Item<T> {
    index: usize,
    id: String,
    name: String,
    stage: Result<T, String>,
}

impl<T> Item<T> {
    fn advance<U>(self, step: impl FnOnce(T) -> Result<Option<U>, String>) -> Option<Item<U>> {
        let Item { index, id, name, stage } = self;
        stage.and_then(step).transpose().map(|stage| Item { index, id, name, stage })
    }
}

/// Items in the order of their index, however their workers finish them.
struct InOrder<T> {
    arriving: Receiver<Item<T>>,
    waiting: BTreeMap<usize, Item<T>>,
    next: usize,
}

impl<T> InOrder<T> {
    fn new(arriving: Receiver<Item<T>>) -> Self {
        InOrder { arriving, waiting: BTreeMap::new(), next: 0 }
    }

    fn stranded(self) -> impl Iterator<Item = Item<T>> {
        self.waiting.into_values()
    }
}

impl<T> Iterator for InOrder<T> {
    type Item = Item<T>;

    fn next(&mut self) -> Option<Item<T>> {
        loop {
            if let Some(item) = self.waiting.remove(&self.next) {
                self.next += 1;
                return Some(item);
            }
            let item = self.arriving.recv().ok()?;
            self.waiting.insert(item.index, item);
        }
    }
}

/// How far decoding may run ahead of rendering: a photo may start decoding once fewer than `ahead` photos before it
/// are still waiting for the render, so at most `ahead` decodes are held besides the one rendering.
struct Window {
    ahead: usize,
    progress: Mutex<Progress>,
    moved: Condvar,
}

#[derive(Default)]
struct Progress {
    rendered: usize,
    closed: bool,
}

impl Window {
    fn new(ahead: usize) -> Self {
        Window { ahead, progress: Mutex::default(), moved: Condvar::new() }
    }

    fn admit(&self, index: usize) -> bool {
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        while !progress.closed && index >= progress.rendered + self.ahead {
            progress = self.moved.wait(progress).unwrap_or_else(|e| e.into_inner());
        }
        !progress.closed
    }

    fn advance(&self) {
        self.progress.lock().unwrap_or_else(|e| e.into_inner()).rendered += 1;
        self.moved.notify_all();
    }

    fn close(&self) {
        self.progress.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.moved.notify_all();
    }
}

struct ClosesWindow<'a>(&'a Window);

impl Drop for ClosesWindow<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct Prepared {
    job: Job,
    source: ExportSource,
}

struct ExportSource {
    decoded: Decoded,
    original: OriginalMetadata,
    depth: Option<Arc<DepthMap>>,
    semantics: Option<Arc<SceneSemantics>>,
}

impl ExportSource {
    fn install(self, engine: &mut Engine) {
        engine.insert(KEY, self.decoded);
        engine.insert_original(KEY, self.original);
        if self.depth.is_some() {
            engine.set_depth(KEY, self.depth);
        }
        if self.semantics.is_some() {
            engine.set_semantics(KEY, self.semantics);
        }
    }
}

struct Captured {
    job: Job,
    captured: CapturedExport,
}

struct Target {
    dir: PathBuf,
    stem: String,
}

struct Rendered {
    target: Target,
    rendered: RenderedExport,
}

/// The file names a batch gives its photos, in the order they render: a name already given in the batch gets a number.
struct Names<'a> {
    choices: &'a Choices,
    folder: Option<&'a Path>,
    rendered: usize,
    given: HashMap<(PathBuf, String), usize>,
}

impl<'a> Names<'a> {
    fn new(choices: &'a Choices, folder: Option<&'a Path>) -> Self {
        Names { choices, folder, rendered: 0, given: HashMap::new() }
    }

    fn next(&mut self, job: &Job) -> Target {
        self.rendered += 1;
        let dir = target_dir(job, &self.choices.destination, self.folder);
        let stem = stem_for(job, self.choices.naming, self.rendered);
        let seen = self.given.entry((dir.clone(), stem.clone())).or_insert(0);
        *seen += 1;
        let stem = if *seen == 1 { stem } else { format!("{stem} {}", *seen) };
        Target { dir, stem }
    }
}

type Queue = std::iter::Enumerate<std::vec::IntoIter<(String, Result<Job, String>)>>;

fn cancelled() -> String {
    "Export cancelled.".into()
}

fn prepare_job(job: Job, choices: &Choices, cancel: &AtomicBool) -> Result<Prepared, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let reused = job.loupe().and_then(Loupe::decoded_and_original);
    let source = prepare_source(&job, choices, reused, cancel)?;
    Ok(Prepared { job, source })
}

fn prepare_source(job: &Job, choices: &Choices, reused: Option<(Decoded, Option<OriginalMetadata>)>, cancel: &AtomicBool) -> Result<ExportSource, String> {
    let _zone = crate::profile::zone!("export prepare", stem = %job.stem);
    let read = || std::fs::read(&job.path).map_err(|e| format!("Couldn't read the photo: {e}"));
    let (decoded, original) = match reused {
        Some((decoded, Some(original))) => (decoded, original),
        Some((decoded, None)) => (decoded, core::extract_original(&read()?)),
        None => {
            let bytes = read()?;
            let original = core::extract_original(&bytes);
            let decoded = core::decode_vec(&job.facts, bytes, max_edge(job, choices)?)?;
            (decoded, original)
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let depth = if job.settings.needs_depth(job.film.as_ref()) && crate::depth::can_estimate() {
        crate::depth::estimate_for_file_cancellable(&job.path, &job.facts, &job.defaults, Some(decoded.clone()), Some(cancel)).ok().map(Arc::new)
    } else {
        None
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let semantics = if job.settings.needs_semantics(job.film.as_ref()) && crate::semantics::available() {
        crate::semantics::estimate_for_file_cancellable(&job.path, &job.facts, &job.defaults, Some(decoded.clone()), Some(cancel)).ok().map(Arc::new)
    } else {
        None
    };
    Ok(ExportSource { decoded, original, depth, semantics })
}

fn capture(engine: &mut Engine, prepared: Prepared, options: &str, wanted: &Wanted) -> Result<Option<Captured>, String> {
    let Prepared { job, source } = prepared;
    let _zone = crate::profile::zone!("export capture", stem = %job.stem);
    library::ensure_luts(engine, job.film.as_ref())?;
    source.install(engine);
    let captured = engine.capture_export_while(KEY, &job.facts, &job.state, options, &job.film_json(), Some(wanted.clone()));
    engine.release(KEY);
    Ok(captured?.map(|captured| Captured { job, captured }))
}

fn finish(captured: Captured, names: &mut Names, wanted: &Wanted) -> Result<Option<Rendered>, String> {
    let Captured { job, captured } = captured;
    let _zone = crate::profile::zone!("export gpu", stem = %job.stem);
    let rendered = core::finish_export_while(captured, Some(wanted.clone()))?;
    Ok(rendered.map(|rendered| Rendered { target: names.next(&job), rendered }))
}

fn encode_and_write(rendered: Rendered, choices: &Choices, ignores: Option<&IgnoreHandle>, cancel: &AtomicBool) -> Result<Option<PathBuf>, String> {
    let Rendered { target, rendered } = rendered;
    let _zone = crate::profile::zone!("export write", stem = %target.stem);
    let encoded = core::encode_export(rendered)?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    write_output(&target.dir, &target.stem, choices.format.extension(), &encoded, choices.conflict, ignores).map(Some)
}

fn wanted_until(cancel: &Arc<AtomicBool>) -> Wanted {
    let cancel = cancel.clone();
    Arc::new(move || !cancel.load(Ordering::Relaxed))
}

fn prepare_stage(queue: &Mutex<Queue>, window: &Window, choices: &Choices, cancel: &AtomicBool, prepared: Sender<Item<Prepared>>) {
    while let Some((index, (id, job))) = queue.lock().unwrap_or_else(|e| e.into_inner()).next() {
        if cancel.load(Ordering::Relaxed) || !window.admit(index) {
            break;
        }
        let item = match job {
            Ok(job) => {
                let name = job.name.clone();
                let stage = crate::perf::initiated(|| prepare_job(job, choices, cancel));
                if stage.is_err() && cancel.load(Ordering::Relaxed) {
                    break;
                }
                Item { index, id, name, stage }
            }
            Err(e) => Item { index, name: id.clone(), id, stage: Err(e) },
        };
        if prepared.send(item).is_err() {
            break;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        window.close();
    }
}

fn capture_stage(prepared: Receiver<Item<Prepared>>, window: &Window, options: &str, cancel: &Arc<AtomicBool>, captured: SyncSender<Item<Captured>>) {
    let _closes = ClosesWindow(window);
    let mut engine = Engine::new();
    let wanted = wanted_until(cancel);
    for item in InOrder::new(prepared) {
        window.advance();
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some(item) = item.advance(|p| crate::perf::initiated(|| capture(&mut engine, p, options, &wanted))) else {
            break;
        };
        if captured.send(item).is_err() {
            break;
        }
    }
}

fn finish_stage(captured: Receiver<Item<Captured>>, names: &mut Names, cancel: &Arc<AtomicBool>, rendered: SyncSender<Item<Rendered>>) {
    let wanted = wanted_until(cancel);
    for item in captured {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some(item) = item.advance(|c| crate::perf::initiated(|| finish(c, names, &wanted))) else {
            break;
        };
        if rendered.send(item).is_err() {
            break;
        }
    }
    crate::gpu::trim();
    crate::perf::settle_soon();
}

fn encode_stage(
    rendered: Arc<Mutex<Receiver<Item<Rendered>>>>,
    choices: &Choices,
    ignores: Option<&IgnoreHandle>,
    cancel: &AtomicBool,
    written: Sender<Item<PathBuf>>,
) {
    loop {
        let next = rendered.lock().unwrap_or_else(|e| e.into_inner()).recv();
        let Ok(item) = next else { break };
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some(item) = item.advance(|r| crate::perf::initiated(|| encode_and_write(r, choices, ignores, cancel))) else {
            break;
        };
        if written.send(item).is_err() {
            break;
        }
    }
}

fn sync_folder(dir: &Path) {
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
}

fn report(written: InOrder<PathBuf>, cancel: &AtomicBool, on_done: &mut impl FnMut(String, String, Result<PathBuf, String>)) {
    let mut folders = HashSet::new();
    let mut written = written;
    let mut report_one = |item: Item<PathBuf>| match item.stage {
        Ok(path) => {
            folders.extend(path.parent().map(Path::to_path_buf));
            on_done(item.id, item.name, Ok(path));
        }
        Err(e) if !cancel.load(Ordering::Relaxed) => on_done(item.id, item.name, Err(e)),
        Err(_) => {}
    };
    written.by_ref().for_each(&mut report_one);
    written.stranded().for_each(report_one);
    folders.iter().for_each(|dir| sync_folder(dir));
}

/// Exports `jobs` in stages that overlap: photos decode two at a time, a photo renders while the next ones decode,
/// and photos encode and write two at a time while the next renders. Results are reported in the order of `jobs`;
/// after `cancel`, only files already written are, and each folder written to is flushed to disk once at the end.
pub fn run_batch(
    jobs: Vec<(String, Result<Job, String>)>,
    choices: Choices,
    folder: Option<PathBuf>,
    ignores: Option<IgnoreHandle>,
    cancel: Arc<AtomicBool>,
    mut on_done: impl FnMut(String, String, Result<PathBuf, String>),
) {
    let _gate = export_gate().lock().unwrap_or_else(|e| e.into_inner());
    let options = choices.options();
    let queue = Mutex::new(jobs.into_iter().enumerate());
    let window = Window::new(PREPARE_WORKERS);
    let mut names = Names::new(&choices, folder.as_deref());
    let (prepared_tx, prepared_rx) = channel();
    let (captured_tx, captured_rx) = sync_channel(1);
    let (rendered_tx, rendered_rx) = sync_channel(1);
    let rendered_rx = Arc::new(Mutex::new(rendered_rx));
    let (written_tx, written_rx) = channel();
    let (queue, window, choices, options, ignores, cancel) = (&queue, &window, &choices, options.as_str(), ignores.as_ref(), &cancel);
    std::thread::scope(|scope| {
        let mut stages = Vec::new();
        for _ in 0..PREPARE_WORKERS {
            let prepared = prepared_tx.clone();
            stages.extend(spawn(scope, "filmlab-export-prepare", move || prepare_stage(queue, window, choices, cancel, prepared)));
        }
        drop(prepared_tx);
        stages.extend(spawn(scope, "filmlab-export-capture", move || capture_stage(prepared_rx, window, options, cancel, captured_tx)));
        let names = &mut names;
        stages.extend(spawn(scope, "filmlab-export-gpu", move || finish_stage(captured_rx, names, cancel, rendered_tx)));
        for _ in 0..ENCODE_WORKERS {
            let (rendered, written) = (rendered_rx.clone(), written_tx.clone());
            stages.extend(spawn(scope, "filmlab-export-encode", move || encode_stage(rendered, choices, ignores, cancel, written)));
        }
        drop((rendered_rx, written_tx));
        report(InOrder::new(written_rx), cancel, &mut on_done);
        for stage in stages {
            let _ = stage.join();
        }
    });
}

fn spawn<'scope>(scope: &'scope Scope<'scope, '_>, name: &str, work: impl FnOnce() + Send + 'scope) -> Option<ScopedJoinHandle<'scope, ()>> {
    std::thread::Builder::new().name(name.into()).spawn_scoped(scope, work).ok()
}

pub fn export_one(engine: &mut Engine, job: &Job, choices: &Choices, folder: Option<&Path>, decoded: Option<Decoded>) -> Result<PathBuf, String> {
    let _zone = crate::profile::zone!("export photo", stem = %job.stem, reused_decode = decoded.is_some());
    let options = choices.options();
    library::ensure_luts(engine, job.film.as_ref())?;
    let reused = decoded.map(|pixels| (pixels, None));
    prepare_source(job, choices, reused, &AtomicBool::new(false))?.install(engine);
    let encoded = engine.export(KEY, &job.facts, &job.state, &options, &job.film_json());
    engine.release(KEY);
    let encoded = encoded?;
    let folder = target_dir(job, &choices.destination, folder);
    let written = write_output(&folder, &job.stem, choices.format.extension(), &encoded, choices.conflict, None);
    sync_folder(&folder);
    written
}

#[cfg(test)]
mod tests;
