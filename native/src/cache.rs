use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use filmlab_engine::darkroom::{DepthMap, Face, SceneSemantics, SemanticKind, SemanticPlane};
use gpui_kit::RenderImage;
use image::ExtendedColorType;
use image::codecs::jpeg::JpegEncoder;
use rayon::prelude::*;

use crate::depth::{f16_to_f32, f32_to_f16};
use crate::film::FilmSettings;

const VERSION: u64 = 1;
const PHYSICAL_LOOK_VERSION: u64 = 2;
const DEPTH_MAGIC: &[u8; 8] = b"FLDEPTH2";
const MANIFEST_MAGIC: &[u8; 8] = b"FLMANIF1";
const MANIFEST_BLOCK: usize = 128;
const MANIFEST_LEVEL: u8 = 1;
const SEM_MAGIC: &[u8; 8] = b"FLSEM001";
const SEM_VERSION: u16 = 3;
const LIMIT: u64 = 2 << 30;
const QUALITY: u8 = 88;
static CACHE_EPOCH: AtomicU64 = AtomicU64::new(1);

pub fn epoch() -> u64 {
    CACHE_EPOCH.load(Ordering::Acquire)
}

/// A decoded thumbnail: RGBA pixels, top row first.
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Identifies a photo file by path, size and modification time.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key(u64);

impl Key {
    pub fn raw(self) -> u64 {
        self.0
    }
}

pub fn hash(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for part in parts {
        for b in part.iter().chain(&[0xff]) {
            h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
        }
    }
    h
}

pub fn look(settings: &str, film: Option<&FilmSettings>, edge: usize, source: usize) -> u64 {
    let lut_dir = crate::stocks::folder();
    let version = if film.is_some_and(|f| f.physical.is_some()) { PHYSICAL_LOOK_VERSION } else { VERSION };
    let film = film.map(|f| f.to_value().to_string()).unwrap_or_default();
    hash(&[
        settings.as_bytes(),
        film.as_bytes(),
        lut_dir.as_os_str().as_encoded_bytes(),
        &edge.to_le_bytes(),
        &source.to_le_bytes(),
        &version.to_le_bytes(),
    ])
}

pub fn dir_path() -> Option<PathBuf> {
    dir()
}

pub fn size_bytes() -> u64 {
    let Some(root) = dir() else { return 0 };
    cache_files(&root).iter().map(|f| f.len).sum()
}

struct CacheFile {
    modified: std::time::SystemTime,
    len: u64,
    path: PathBuf,
}

fn cache_files(root: &Path) -> Vec<CacheFile> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(root) else { return files };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            let nested = fs::read_dir(entry.path()).into_iter().flatten().flatten();
            files.extend(nested.filter_map(|e| cache_file(e.path(), e.metadata().ok()?)));
        } else {
            files.extend(cache_file(entry.path(), meta));
        }
    }
    files
}

fn cache_file(path: PathBuf, meta: fs::Metadata) -> Option<CacheFile> {
    meta.is_file().then(|| CacheFile { modified: meta.modified().unwrap_or(UNIX_EPOCH), len: meta.len(), path })
}

pub fn clear_all() -> u64 {
    let before = size_bytes();
    let epoch = CACHE_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    let Some(root) = dir() else { return 0 };
    let trash = root.with_file_name(format!("Filmlab.clearing.{}-{epoch}", std::process::id()));
    let moved = fs::rename(&root, &trash).is_ok();
    let _ = fs::create_dir_all(&root);
    if moved {
        std::thread::spawn(move || {
            let _ = fs::remove_dir_all(&trash);
        });
    } else if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    before
}

fn dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Caches/Filmlab"))
}

/// A file's size and modification time, which change whenever its contents do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    pub size: u64,
    pub modified_ns: u64,
}

pub fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    let modified_ns = u64::try_from(meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()?;
    Some(Stamp { size: meta.len(), modified_ns })
}

impl Key {
    pub fn of(path: &Path, stamp: Stamp) -> Key {
        let modified_ns = u128::from(stamp.modified_ns);
        Key(hash(&[path.as_os_str().as_encoded_bytes(), &stamp.size.to_le_bytes(), &modified_ns.to_le_bytes()]))
    }
}

pub fn key(path: &Path) -> Option<Key> {
    Some(Key::of(path, stamp(path)?))
}

fn file(key: &Key, ext: &str) -> Option<PathBuf> {
    Some(dir()?.join(format!("{:016x}.{ext}", key.0)))
}

struct FieldDiskStore;

impl filmlab_engine::core::FieldStore for FieldDiskStore {
    fn load(&self, key: u64) -> Option<Vec<u8>> {
        fs::read(dir()?.join(format!("df-{key:016x}.bin"))).ok()
    }

    fn store(&self, key: u64, bytes: &[u8]) {
        if let Some(target) = dir().map(|d| d.join(format!("df-{key:016x}.bin"))) {
            write(target, bytes);
        }
    }
}

pub fn install_field_store() {
    filmlab_engine::core::install_field_store(Box::new(FieldDiskStore));
}

fn write(target: PathBuf, bytes: &[u8]) {
    let start_epoch = CACHE_EPOCH.load(Ordering::Acquire);
    let Some(parent) = target.parent() else { return };
    let _ = fs::create_dir_all(parent);
    let tmp = target.with_extension(format!("tmp{:?}", std::thread::current().id()).replace(['(', ')'], ""));
    if fs::write(&tmp, bytes).is_ok() && (CACHE_EPOCH.load(Ordering::Acquire) != start_epoch || fs::rename(&tmp, &target).is_err()) {
        let _ = fs::remove_file(&tmp);
    }
}

pub fn probe(key: &Key) -> Option<String> {
    String::from_utf8(fs::read(file(key, "probe")?).ok()?).ok()
}

pub fn store_probe(key: &Key, json: &str) {
    if let Some(target) = file(key, "probe") {
        write(target, json.as_bytes());
    }
}

/// The cached thumbnail when it was rendered with the same `look`.
pub fn thumbnail(key: &Key, look: u64) -> Option<Pixels> {
    let bytes = fs::read(file(key, "thumb")?).ok()?;
    let (head, jpeg) = bytes.split_at_checked(8)?;
    if head != look.to_le_bytes() {
        return None;
    }
    let image = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).ok()?.into_rgba8();
    Some(Pixels { width: image.width(), height: image.height(), rgba: image.into_raw() })
}

/// The `look` the cached thumbnail was rendered with, read without decoding it.
pub fn thumbnail_look(key: &Key) -> Option<u64> {
    let mut head = [0u8; 8];
    fs::File::open(file(key, "thumb")?).ok()?.read_exact(&mut head).ok()?;
    Some(u64::from_le_bytes(head))
}

/// JPEG bytes of the RGBA pixels, ready for `store_thumbnail`.
pub fn encode(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, QUALITY).encode(&rgb, width, height, ExtendedColorType::Rgb8).ok()?;
    Some(out)
}

pub fn store_thumbnail(key: &Key, look: u64, jpeg: &[u8]) {
    if let Some(target) = file(key, "thumb") {
        let mut bytes = look.to_le_bytes().to_vec();
        bytes.extend_from_slice(jpeg);
        write(target, &bytes);
    }
}

pub fn depth(key: &Key) -> Option<DepthMap> {
    read_depth(file(key, "depth")?)
}

pub fn store_depth(key: &Key, map: &DepthMap) {
    if let Some(target) = file(key, "depth") {
        write_depth(target, map);
    }
}

/// The quick relative depth the Neural Engine estimated, kept apart from the metric depth that replaces it.
pub fn fast_depth(key: &Key) -> Option<DepthMap> {
    read_depth(file(key, "fastdepth")?).map(DepthMap::with_relative_scale)
}

pub fn store_fast_depth(key: &Key, map: &DepthMap) {
    if let Some(target) = file(key, "fastdepth") {
        write_depth(target, map);
    }
}

fn read_depth(path: PathBuf) -> Option<DepthMap> {
    let bytes = fs::read(path).ok()?;
    let (head, body) = bytes.split_at_checked(20)?;
    if &head[..8] != DEPTH_MAGIC {
        return None;
    }
    let w = u32::from_le_bytes(head[8..12].try_into().ok()?) as usize;
    let h = u32::from_le_bytes(head[12..16].try_into().ok()?) as usize;
    let f_px = f32::from_le_bytes(head[16..20].try_into().ok()?);
    if w < 2 || h < 2 || body.len() != w.checked_mul(h)?.checked_mul(2)? {
        return None;
    }
    let metres: Vec<f32> = body.as_chunks::<2>().0.iter().map(|b| f16_to_f32(u16::from_le_bytes(*b))).collect();
    Some(DepthMap::new(w, h, metres, f_px))
}

fn write_depth(target: PathBuf, map: &DepthMap) {
    let mut bytes = Vec::with_capacity(20 + map.metres.len() * 2);
    bytes.extend_from_slice(DEPTH_MAGIC);
    bytes.extend_from_slice(&(map.width as u32).to_le_bytes());
    bytes.extend_from_slice(&(map.height as u32).to_le_bytes());
    bytes.extend_from_slice(&map.f_px.to_le_bytes());
    for &m in &map.metres {
        bytes.extend_from_slice(&f32_to_f16(m).to_le_bytes());
    }
    write(target, &bytes);
}

pub fn semantics(key: &Key) -> Option<SceneSemantics> {
    let bytes = fs::read(file(key, "sem")?).ok()?;
    if bytes.len() < 32 {
        return None;
    }
    let (payload, tail) = bytes.split_at(bytes.len() - 8);
    let expected = u64::from_le_bytes(tail.try_into().ok()?);
    if hash(&[payload]) != expected {
        return None;
    }
    if &payload[..8] != SEM_MAGIC {
        return None;
    }
    let version = u16::from_le_bytes(payload[8..10].try_into().ok()?);
    if version != SEM_VERSION {
        return None;
    }
    let tiers = payload[10];
    let plane_count = payload[11] as usize;
    let width = u32::from_le_bytes(payload[12..16].try_into().ok()?) as usize;
    let height = u32::from_le_bytes(payload[16..20].try_into().ok()?) as usize;
    let face_count = u16::from_le_bytes(payload[20..22].try_into().ok()?) as usize;
    let class_count = u16::from_le_bytes(payload[22..24].try_into().ok()?) as usize;
    let mut at = 24usize;
    let read_u32 = |buf: &[u8], pos: &mut usize| -> Option<u32> {
        let slice = buf.get(*pos..*pos + 4)?;
        *pos += 4;
        Some(u32::from_le_bytes(slice.try_into().ok()?))
    };
    let read_f32 = |buf: &[u8], pos: &mut usize| -> Option<f32> { Some(f32::from_bits(read_u32(buf, pos)?)) };

    let mut meta = Vec::with_capacity(plane_count);
    for _ in 0..plane_count {
        let kind = SemanticKind::from_u8(*payload.get(at)?)?;
        let tier = *payload.get(at + 1)?;
        at += 4;
        let reliability = read_f32(payload, &mut at)?;
        meta.push((kind, tier, reliability));
    }
    let mut faces = Vec::with_capacity(face_count);
    for _ in 0..face_count {
        let box_norm = [
            read_f32(payload, &mut at)?,
            read_f32(payload, &mut at)?,
            read_f32(payload, &mut at)?,
            read_f32(payload, &mut at)?,
        ];
        let mut hull = [[0.0f32; 2]; 8];
        for pt in &mut hull {
            pt[0] = read_f32(payload, &mut at)?;
            pt[1] = read_f32(payload, &mut at)?;
        }
        let hull_len = *payload.get(at)?;
        at += 4;
        let yaw = read_f32(payload, &mut at)?;
        let quality = read_f32(payload, &mut at)?;
        let reliability = read_f32(payload, &mut at)?;
        faces.push(Face { box_norm, hull, hull_len, yaw, quality, reliability });
    }
    let mut classes = Vec::with_capacity(class_count);
    for _ in 0..class_count {
        let nlen = u16::from_le_bytes(payload.get(at..at + 2)?.try_into().ok()?) as usize;
        at += 2;
        let name = std::str::from_utf8(payload.get(at..at + nlen)?).ok()?.to_string();
        at += nlen;
        let conf = read_f32(payload, &mut at)?;
        classes.push((name, conf));
    }
    let body_len = read_u32(payload, &mut at)? as usize;
    let compressed = payload.get(at..at + body_len)?;
    let raw = if plane_count == 0 {
        Vec::new()
    } else {
        miniz_oxide::inflate::decompress_to_vec(compressed).ok()?
    };
    let plane_len = width.checked_mul(height)?;
    if raw.len() != plane_len.checked_mul(plane_count)? {
        return None;
    }
    let mut planes = Vec::with_capacity(plane_count);
    for (idx, (kind, tier, reliability)) in meta.into_iter().enumerate() {
        let start = idx * plane_len;
        planes.push(SemanticPlane { kind, tier, reliability, alpha: raw[start..start + plane_len].to_vec() });
    }
    Some(SceneSemantics::new(width, height, planes, faces, classes, tiers))
}

pub fn store_semantics(key: &Key, sem: &SceneSemantics) {
    let Some(target) = file(key, "sem") else { return };
    let mut bytes = Vec::new();
    bytes.extend_from_slice(SEM_MAGIC);
    bytes.extend_from_slice(&SEM_VERSION.to_le_bytes());
    bytes.push(sem.tiers);
    bytes.push(sem.planes.len().min(255) as u8);
    bytes.extend_from_slice(&(sem.width as u32).to_le_bytes());
    bytes.extend_from_slice(&(sem.height as u32).to_le_bytes());
    bytes.extend_from_slice(&(sem.faces.len().min(u16::MAX as usize) as u16).to_le_bytes());
    bytes.extend_from_slice(&(sem.classes.len().min(u16::MAX as usize) as u16).to_le_bytes());
    for p in sem.planes.iter().take(255) {
        bytes.push(p.kind as u8);
        bytes.push(p.tier);
        bytes.extend_from_slice(&[0u8; 2]);
        bytes.extend_from_slice(&p.reliability.to_le_bytes());
    }
    for f in sem.faces.iter().take(u16::MAX as usize) {
        for v in f.box_norm {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        for pt in f.hull {
            bytes.extend_from_slice(&pt[0].to_le_bytes());
            bytes.extend_from_slice(&pt[1].to_le_bytes());
        }
        bytes.push(f.hull_len);
        bytes.extend_from_slice(&[0u8; 3]);
        bytes.extend_from_slice(&f.yaw.to_le_bytes());
        bytes.extend_from_slice(&f.quality.to_le_bytes());
        bytes.extend_from_slice(&f.reliability.to_le_bytes());
    }
    for (name, conf) in sem.classes.iter().take(u16::MAX as usize) {
        let nb = name.as_bytes();
        let nlen = nb.len().min(u16::MAX as usize);
        bytes.extend_from_slice(&(nlen as u16).to_le_bytes());
        bytes.extend_from_slice(&nb[..nlen]);
        bytes.extend_from_slice(&conf.to_le_bytes());
    }
    let compressed = if sem.planes.is_empty() {
        Vec::new()
    } else {
        let mut raw = Vec::with_capacity(sem.width * sem.height * sem.planes.len());
        for p in sem.planes.iter().take(255) {
            raw.extend_from_slice(&p.alpha);
        }
        miniz_oxide::deflate::compress_to_vec(&raw, 4)
    };
    bytes.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&compressed);
    let checksum = hash(&[&bytes]);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    write(target, &bytes);
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Sam3Cached {
    pub coarse: Option<lightcraft_develop::SegMask>,
    #[serde(default)]
    pub details: Vec<lightcraft_develop::SegMask>,
    #[serde(default)]
    pub boxes: Vec<[f32; 4]>,
}

const SAM3_JSON_MAGIC: &[u8; 8] = b"FLSAM303";
const SAM3_MAGIC: &[u8; 8] = b"FLSAM304";
const MASK_BYTES: u8 = 0;
const MASK_TEXT: u8 = 1;
const SAM3_MAX_DETAILS: usize = 64;
const SAM3_MAX_BOXES: usize = 4096;

pub fn sam3_embed_dir() -> Option<PathBuf> {
    let target = dir()?.join("sam3-embeddings");
    fs::create_dir_all(&target).ok()?;
    Some(target)
}

fn sam3_file(key: &Key, look_hash: u64, prompt: &str) -> Option<PathBuf> {
    let sub = hash(&[&look_hash.to_le_bytes(), prompt.as_bytes()]);
    Some(dir()?.join(format!("{:016x}-{sub:016x}.sam3", key.0)))
}

pub fn sam3_mask(key: &Key, look_hash: u64, prompt: &str) -> Option<Sam3Cached> {
    decode_sam3(&fs::read(sam3_file(key, look_hash, prompt)?).ok()?)
}

fn decode_sam3(bytes: &[u8]) -> Option<Sam3Cached> {
    if bytes.len() < 16 {
        return None;
    }
    let (magic, rest) = bytes.split_at(8);
    let (payload, tail) = rest.split_at(rest.len() - 8);
    let expected = u64::from_le_bytes(tail.try_into().ok()?);
    if hash(&[magic, payload]) != expected {
        return None;
    }
    match magic {
        m if m == SAM3_MAGIC => read_sam3(payload),
        m if m == SAM3_JSON_MAGIC => serde_json::from_slice(payload).ok(),
        _ => None,
    }
}

pub fn store_sam3_mask(key: &Key, look_hash: u64, prompt: &str, entry: &Sam3Cached, start_epoch: u64) {
    if epoch() != start_epoch {
        return;
    }
    let Some(target) = sam3_file(key, look_hash, prompt) else { return };
    let out = encode_sam3(entry);
    if epoch() == start_epoch {
        write(target, &out);
    }
}

fn encode_sam3(entry: &Sam3Cached) -> Vec<u8> {
    let mut payload = Vec::new();
    match &entry.coarse {
        Some(mask) => {
            payload.push(1);
            put_mask(&mut payload, mask);
        }
        None => payload.push(0),
    }
    let details = &entry.details[..entry.details.len().min(SAM3_MAX_DETAILS)];
    payload.extend_from_slice(&(details.len() as u16).to_le_bytes());
    for mask in details {
        put_mask(&mut payload, mask);
    }
    let boxes = &entry.boxes[..entry.boxes.len().min(SAM3_MAX_BOXES)];
    payload.extend_from_slice(&(boxes.len() as u32).to_le_bytes());
    for b in boxes {
        for v in b {
            payload.extend_from_slice(&v.to_le_bytes());
        }
    }
    let sum = hash(&[SAM3_MAGIC, &payload]);
    let mut out = Vec::with_capacity(16 + payload.len());
    out.extend_from_slice(SAM3_MAGIC);
    out.extend_from_slice(&payload);
    out.extend_from_slice(&sum.to_le_bytes());
    out
}

fn put_mask(out: &mut Vec<u8>, mask: &lightcraft_develop::SegMask) {
    use base64::Engine as _;
    out.extend_from_slice(&mask.side.to_le_bytes());
    match mask.rect {
        Some(rect) => {
            out.push(1);
            for v in rect {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        None => out.push(0),
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(&mask.data)
        .ok()
        .filter(|raw| base64::engine::general_purpose::STANDARD.encode(raw) == mask.data);
    let (encoding, body) = match &raw {
        Some(raw) => (MASK_BYTES, raw.as_slice()),
        None => (MASK_TEXT, mask.data.as_bytes()),
    };
    out.push(encoding);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let out = self.bytes.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(out)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn text(&mut self, len: usize) -> Option<&'a str> {
        std::str::from_utf8(self.take(len)?).ok()
    }

    fn stamp(&mut self) -> Option<Stamp> {
        Some(Stamp { size: self.u64()?, modified_ns: self.u64()? })
    }

    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn mask(&mut self) -> Option<lightcraft_develop::SegMask> {
        use base64::Engine as _;
        let side = self.u32()?;
        let rect = match self.u8()? {
            0 => None,
            1 => Some([self.f64()?, self.f64()?, self.f64()?, self.f64()?]),
            _ => return None,
        };
        let encoding = self.u8()?;
        let len = self.u32()? as usize;
        let body = self.take(len)?;
        let data = match encoding {
            MASK_BYTES => base64::engine::general_purpose::STANDARD.encode(body),
            MASK_TEXT => std::str::from_utf8(body).ok()?.to_string(),
            _ => return None,
        };
        Some(lightcraft_develop::SegMask { side, data, rect })
    }
}

fn read_sam3(payload: &[u8]) -> Option<Sam3Cached> {
    let mut c = Cursor { bytes: payload, at: 0 };
    let coarse = match c.u8()? {
        0 => None,
        1 => Some(c.mask()?),
        _ => return None,
    };
    let detail_count = usize::from(c.u16()?);
    if detail_count > SAM3_MAX_DETAILS {
        return None;
    }
    let details = (0..detail_count).map(|_| c.mask()).collect::<Option<Vec<_>>>()?;
    let box_count = c.u32()? as usize;
    if box_count > SAM3_MAX_BOXES {
        return None;
    }
    let boxes = (0..box_count).map(|_| Some([c.f32()?, c.f32()?, c.f32()?, c.f32()?])).collect::<Option<Vec<_>>>()?;
    (c.at == payload.len()).then_some(Sam3Cached { coarse, details, boxes })
}

/// What the cache knows of one photo in a folder, valid while the photo still has `photo`'s stamp: its probe, its
/// state as read from a sidecar that still has `sidecar`'s stamp, and the look its cached thumbnail was rendered with.
#[derive(Clone, Debug, PartialEq)]
pub struct ManifestEntry {
    pub photo: Stamp,
    pub sidecar: Option<Stamp>,
    pub probe: Arc<str>,
    pub state: Option<Arc<str>>,
    pub look: Option<u64>,
}

/// Every photo of one folder the cache knows, read in one file so reopening the folder needs no file per photo.
#[derive(Clone, Default)]
pub struct Manifest {
    entries: HashMap<String, ManifestEntry>,
    target: Option<PathBuf>,
    epoch: u64,
    changed: bool,
}

impl Manifest {
    /// The manifest stored for `folder`, or an empty one bound to it when none is stored or it no longer reads.
    pub fn open(folder: &Path, recursive: bool) -> Manifest {
        let target = manifest_file(folder, recursive);
        let stored = target.as_ref().and_then(|t| fs::read(t).ok()).and_then(|bytes| Manifest::decode(&bytes, build_stamp()));
        Manifest { target, epoch: epoch(), ..stored.unwrap_or_default() }
    }

    pub fn entry(&self, name: &str) -> Option<&ManifestEntry> {
        self.entries.get(name)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn remember(&mut self, name: &str, entry: ManifestEntry) {
        if self.entries.get(name) != Some(&entry) {
            self.entries.insert(name.to_string(), entry);
            self.changed = true;
        }
    }

    pub fn remember_look(&mut self, name: &str, look: u64) {
        if let Some(entry) = self.entries.get_mut(name)
            && entry.look != Some(look)
        {
            entry.look = Some(look);
            self.changed = true;
        }
    }

    pub fn keep_only(&mut self, keep: impl Fn(&str) -> bool) {
        let before = self.entries.len();
        self.entries.retain(|name, _| keep(name));
        self.changed |= self.entries.len() != before;
    }

    /// A copy to save when anything changed since the last one was taken.
    pub fn take_changes(&mut self) -> Option<Manifest> {
        std::mem::take(&mut self.changed).then(|| self.clone())
    }

    /// Writes the manifest over the stored one, unless the cache was cleared since it was opened.
    pub fn save(&self) {
        let Some(target) = &self.target else { return };
        if self.epoch != epoch() {
            return;
        }
        let bytes = self.encode(build_stamp());
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if self.epoch == epoch() {
            let _ = crate::files::write_replacing(target, &bytes);
        }
    }

    fn encode(&self, build: u64) -> Vec<u8> {
        let mut names: Vec<&String> = self.entries.keys().collect();
        names.sort_unstable();
        let blocks: Vec<(usize, Vec<u8>)> = names
            .par_chunks(MANIFEST_BLOCK)
            .map(|chunk| {
                let mut raw = Vec::new();
                for name in chunk {
                    put_entry(&mut raw, name, &self.entries[*name]);
                }
                (raw.len(), miniz_oxide::deflate::compress_to_vec_zlib(&raw, MANIFEST_LEVEL))
            })
            .collect();
        let mut out = Vec::with_capacity(20 + blocks.iter().map(|(_, packed)| packed.len() + 8).sum::<usize>());
        out.extend_from_slice(MANIFEST_MAGIC);
        out.extend_from_slice(&build.to_le_bytes());
        out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        for (raw_len, packed) in &blocks {
            out.extend_from_slice(&(*raw_len as u32).to_le_bytes());
            out.extend_from_slice(&(packed.len() as u32).to_le_bytes());
            out.extend_from_slice(packed);
        }
        out
    }

    fn decode(bytes: &[u8], build: u64) -> Option<Manifest> {
        let mut c = Cursor { bytes, at: 0 };
        if c.take(8)? != MANIFEST_MAGIC || c.u64()? != build {
            return None;
        }
        let count = c.u32()? as usize;
        let mut blocks = Vec::with_capacity(count.min(bytes.len() / 8));
        for _ in 0..count {
            let raw_len = c.u32()? as usize;
            let packed_len = c.u32()? as usize;
            blocks.push((raw_len, c.take(packed_len)?));
        }
        if c.at != bytes.len() {
            return None;
        }
        let parsed: Vec<Vec<(String, ManifestEntry)>> = blocks.par_iter().map(|&(raw_len, packed)| read_block(raw_len, packed)).collect::<Option<_>>()?;
        Some(Manifest { entries: parsed.into_iter().flatten().collect(), ..Manifest::default() })
    }
}

fn read_block(raw_len: usize, packed: &[u8]) -> Option<Vec<(String, ManifestEntry)>> {
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(packed, raw_len).ok()?;
    let mut c = Cursor { bytes: &raw, at: 0 };
    let mut entries = Vec::with_capacity(MANIFEST_BLOCK);
    while c.at < raw.len() {
        entries.push(read_entry(&mut c)?);
    }
    Some(entries)
}

fn read_entry(c: &mut Cursor) -> Option<(String, ManifestEntry)> {
    let name_len = usize::from(c.u16()?);
    let name = c.text(name_len)?.to_string();
    let photo = c.stamp()?;
    let sidecar = match c.u8()? {
        0 => None,
        1 => Some(c.stamp()?),
        _ => return None,
    };
    let look = match c.u8()? {
        0 => None,
        1 => Some(c.u64()?),
        _ => return None,
    };
    let probe_len = c.u32()? as usize;
    let probe = Arc::from(c.text(probe_len)?);
    let state = match c.u8()? {
        0 => None,
        1 => {
            let len = c.u32()? as usize;
            Some(Arc::from(c.text(len)?))
        }
        _ => return None,
    };
    Some((name, ManifestEntry { photo, sidecar, probe, state, look }))
}

fn put_entry(out: &mut Vec<u8>, name: &str, entry: &ManifestEntry) {
    let name = &name.as_bytes()[..name.len().min(usize::from(u16::MAX))];
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name);
    put_stamp(out, entry.photo);
    match entry.sidecar {
        Some(stamp) => {
            out.push(1);
            put_stamp(out, stamp);
        }
        None => out.push(0),
    }
    match entry.look {
        Some(look) => {
            out.push(1);
            out.extend_from_slice(&look.to_le_bytes());
        }
        None => out.push(0),
    }
    out.extend_from_slice(&(entry.probe.len() as u32).to_le_bytes());
    out.extend_from_slice(entry.probe.as_bytes());
    match &entry.state {
        Some(state) => {
            out.push(1);
            out.extend_from_slice(&(state.len() as u32).to_le_bytes());
            out.extend_from_slice(state.as_bytes());
        }
        None => out.push(0),
    }
}

fn put_stamp(out: &mut Vec<u8>, stamp: Stamp) {
    out.extend_from_slice(&stamp.size.to_le_bytes());
    out.extend_from_slice(&stamp.modified_ns.to_le_bytes());
}

fn manifest_file(folder: &Path, recursive: bool) -> Option<PathBuf> {
    let canonical = fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let folder_hash = hash(&[canonical.as_os_str().as_encoded_bytes(), &[u8::from(recursive)]]);
    Some(dir()?.join(format!("folder-{folder_hash:016x}.manifest")))
}

/// Changes with every build of the app, so states read from sidecars by an older build's parser are read again.
fn build_stamp() -> u64 {
    static BUILD: OnceLock<u64> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        let stamp = exe.as_deref().and_then(stamp);
        hash(&[&VERSION.to_le_bytes(), &stamp.map_or(0, |s| s.size).to_le_bytes(), &stamp.map_or(0, |s| s.modified_ns).to_le_bytes()])
    })
}

const LAST_FRAME_MAGIC: &[u8; 8] = b"FLLAST01";

/// The fit frame the last session showed when it quit, decoded for the window: drawn on the first frame of the next
/// launch while the photo itself is read and developed again.
pub struct RestoredFrame {
    pub photo: PathBuf,
    pub width: u32,
    pub height: u32,
    pub image: Arc<RenderImage>,
}

static LAST_FRAME: Mutex<Option<std::thread::JoinHandle<Option<RestoredFrame>>>> = Mutex::new(None);

fn last_frame_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/Filmlab/last_frame.bin"))
}

/// Changes whenever the photo file or its sidecar does, so a stored frame of an older edit is never shown.
fn edit_stamp(photo: &Path) -> Option<u64> {
    let photo_key = key(photo)?;
    let sidecar = fs::metadata(photo.with_extension("xmp")).ok();
    let sidecar_time = sidecar.as_ref().and_then(|m| m.modified().ok()?.duration_since(UNIX_EPOCH).ok()).map_or(0, |t| t.as_nanos());
    let sidecar_len = sidecar.map_or(0, |m| m.len());
    Some(hash(&[&photo_key.raw().to_le_bytes(), &sidecar_time.to_le_bytes(), &sidecar_len.to_le_bytes(), &PHYSICAL_LOOK_VERSION.to_le_bytes()]))
}

/// Stores `rgba`, the fit frame of `photo` as it stands now, to show first when the next launch reopens it.
pub fn store_last_frame(photo: &Path, width: u32, height: u32, rgba: &[u8]) {
    let (Some(target), Some(stamp)) = (last_frame_path(), edit_stamp(photo)) else { return };
    let Some(jpeg) = encode(width, height, rgba) else { return };
    let path = photo.as_os_str().as_encoded_bytes();
    let Ok(path_len) = u32::try_from(path.len()) else { return };
    let mut bytes = Vec::with_capacity(32 + path.len() + jpeg.len());
    bytes.extend_from_slice(LAST_FRAME_MAGIC);
    bytes.extend_from_slice(&stamp.to_le_bytes());
    bytes.extend_from_slice(&path_len.to_le_bytes());
    bytes.extend_from_slice(path);
    bytes.extend_from_slice(&jpeg);
    if let Some(dir) = target.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = crate::files::write_replacing(&target, &bytes);
}

fn read_last_frame(photo: PathBuf) -> Option<RestoredFrame> {
    let bytes = fs::read(last_frame_path()?).ok()?;
    let rest = bytes.strip_prefix(LAST_FRAME_MAGIC)?;
    let (stamp, rest) = rest.split_first_chunk::<8>()?;
    let (path_len, rest) = rest.split_first_chunk::<4>()?;
    let (path, jpeg) = rest.split_at_checked(usize::try_from(u32::from_le_bytes(*path_len)).ok()?)?;
    if path != photo.as_os_str().as_encoded_bytes() || Some(u64::from_le_bytes(*stamp)) != edit_stamp(&photo) {
        return None;
    }
    let decoded = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).ok()?.into_rgba8();
    let (width, height) = decoded.dimensions();
    let image = crate::pictures::image_of(width, height, decoded.into_raw())?;
    Some(RestoredFrame { photo, width, height, image })
}

/// Starts reading the frame stored for the photo the last session had open, when that session is to be reopened and
/// the photo is unchanged since; `take_last_frame` collects it.
pub fn preload_last_frame() {
    let Some((folder, Some(photo))) = crate::preferences::last_session() else { return };
    let reading = std::thread::Builder::new().name("filmlab-last-frame".into()).spawn(move || read_last_frame(folder.join(photo)));
    if let (Ok(reading), Ok(mut slot)) = (reading, LAST_FRAME.lock()) {
        *slot = Some(reading);
    }
}

/// The frame `preload_last_frame` read, waiting for it if it is still being read.
pub fn take_last_frame() -> Option<RestoredFrame> {
    let reading = LAST_FRAME.lock().ok()?.take()?;
    reading.join().ok().flatten()
}

/// Deletes the oldest entries once the cache passes its size limit, once per process.
pub fn prune() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(|| {
            let Some(dir) = dir() else { return };
            let mut files = cache_files(&dir);
            let mut total: u64 = files.iter().map(|f| f.len).sum();
            files.sort_by_key(|f| f.modified);
            for file in files {
                if total <= LIMIT {
                    break;
                }
                if fs::remove_file(&file.path).is_ok() {
                    total -= file.len;
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_develop::SegMask;

    fn sample_sam3() -> Sam3Cached {
        let side = 64usize;
        let logits: Vec<f32> = (0..side * side).map(|i| if (i % side) < side / 2 { 6.0 } else { -6.0 }).collect();
        let coarse = SegMask::from_logits(side, &logits);
        let detail = SegMask::from_logits_in(side, &logits, [0.25, 0.1, 0.75, 0.6]);
        let odd = SegMask { side: 8, data: "not base64!".into(), rect: None };
        Sam3Cached { coarse: Some(coarse), details: vec![detail, odd], boxes: vec![[0.1, 0.2, 0.3, 0.4], [0.5, 0.5, 0.9, 1.0]] }
    }

    fn json_file(entry: &Sam3Cached) -> Vec<u8> {
        let payload = serde_json::to_vec(entry).expect("json");
        let sum = hash(&[SAM3_JSON_MAGIC, &payload]);
        let mut out = SAM3_JSON_MAGIC.to_vec();
        out.extend_from_slice(&payload);
        out.extend_from_slice(&sum.to_le_bytes());
        out
    }

    fn same(a: &Sam3Cached, b: &Sam3Cached) -> bool {
        serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
    }

    #[test]
    fn sam3_masks_round_trip_through_the_disk_in_the_smaller_binary_format() {
        let entry = sample_sam3();
        let binary = encode_sam3(&entry);
        assert_eq!(&binary[..8], SAM3_MAGIC);
        let back = decode_sam3(&binary).expect("binary entry");
        assert!(same(&back, &entry));
        assert_eq!(back.coarse.as_ref().and_then(SegMask::logits), entry.coarse.as_ref().and_then(SegMask::logits));
        assert!(binary.len() < json_file(&entry).len());
        let empty = Sam3Cached { coarse: None, details: Vec::new(), boxes: Vec::new() };
        assert!(same(&decode_sam3(&encode_sam3(&empty)).expect("empty entry"), &empty));
        let key = Key(0x5a3_0000_0000_0002);
        store_sam3_mask(&key, 7, "sky", &entry, epoch());
        let loaded = sam3_mask(&key, 7, "sky");
        if let Some(p) = sam3_file(&key, 7, "sky") {
            let _ = fs::remove_file(p);
        }
        assert!(same(&loaded.expect("stored entry"), &entry));
    }

    #[test]
    fn old_json_sam3_files_still_load_and_damaged_ones_miss() {
        let entry = sample_sam3();
        assert!(same(&decode_sam3(&json_file(&entry)).expect("json entry"), &entry));
        let mut damaged = encode_sam3(&entry);
        let mid = damaged.len() / 2;
        damaged[mid] ^= 0x55;
        assert!(decode_sam3(&damaged).is_none());
        let mut bad_json = json_file(&entry);
        bad_json[9] = b'#';
        assert!(decode_sam3(&bad_json).is_none());
        assert!(decode_sam3(b"FLSAM999").is_none());
        assert!(decode_sam3(&[]).is_none());
    }

    fn folder_of(count: usize) -> Manifest {
        let mut manifest = Manifest::default();
        for i in 0..count {
            let name = format!("2026/roll-{}/R{i:07}.DNG", i / 500);
            let probe = format!(r#"{{"facts":{{"name":"R{i:07}.DNG","width":4000,"height":6000}},"defaults":{{"exposure":{}}},"pad":"{}"}}"#, i % 7, "x".repeat(3000));
            let sidecar = (i % 3 == 0).then_some(Stamp { size: 900 + i as u64, modified_ns: 1_700_000_000_000_000_000 + i as u64 });
            let state = sidecar.map(|_| Arc::from(format!(r#"{{"rating":{}}}"#, i % 6)));
            let look = (i % 5 != 0).then_some(i as u64 * 31);
            let entry = ManifestEntry { photo: Stamp { size: 24_000_000 + i as u64, modified_ns: 1_690_000_000_000_000_000 + i as u64 }, sidecar, probe: Arc::from(probe), state, look };
            manifest.remember(&name, entry);
        }
        manifest
    }

    #[test]
    fn a_folder_manifest_reads_back_whole_from_one_file_and_misses_after_a_rebuild_or_damage() {
        let folder = folder_of(1000);
        let bytes = folder.encode(7);
        let started = std::time::Instant::now();
        let back = Manifest::decode(&bytes, 7).expect("decoded manifest");
        eprintln!("manifest: {} photos, {} KiB, decoded in {:?}", back.len(), bytes.len() / 1024, started.elapsed());
        assert_eq!(back.entries, folder.entries);
        assert!(Manifest::decode(&bytes, 8).is_none(), "another build's manifest");
        let mut damaged = bytes.clone();
        let mid = damaged.len() / 2;
        damaged[mid] ^= 0x55;
        assert!(Manifest::decode(&damaged, 7).is_none());
        assert!(Manifest::decode(&bytes[..bytes.len() - 1], 7).is_none());
        let mut grown = back.clone();
        assert!(grown.take_changes().is_none());
        grown.remember_look("2026/roll-0/R0000000.DNG", 99);
        grown.keep_only(|name| name.starts_with("2026/roll-0/"));
        let saved = grown.take_changes().expect("changes to save");
        assert_eq!(saved.len(), 500);
        assert_eq!(saved.entry("2026/roll-0/R0000000.DNG").and_then(|e| e.look), Some(99));
        assert!(grown.take_changes().is_none());
    }

    #[test]
    fn fast_depth_stays_relative_after_a_metric_map_is_cached() {
        let key = Key(0xd370_0000_0000_0001);
        store_fast_depth(&key, &DepthMap::synthetic(32, 24).with_relative_scale());
        store_depth(&key, &DepthMap::synthetic(64, 48));
        let fast = fast_depth(&key).expect("relative map");
        let metric = depth(&key).expect("metric map");
        for ext in ["fastdepth", "depth"] {
            fs::remove_file(file(&key, ext).expect("depth cache path")).expect("cleanup");
        }
        assert!(fast.relative);
        assert!(!metric.relative);
        assert_eq!((fast.width, fast.height), (32, 24));
        assert_eq!((metric.width, metric.height), (64, 48));
    }

    #[test]
    fn semantics_round_trip() {
        let mut sem = SceneSemantics::synthetic(64, 48);
        sem.classes.push(("outdoor".into(), 0.92));
        sem.classes.push(("portrait".into(), 0.81));
        let key = Key(0x5e4a_0000_0000_0001);
        store_semantics(&key, &sem);
        let loaded = semantics(&key).expect("cached semantics");
        assert_eq!(loaded.width, sem.width);
        assert_eq!(loaded.height, sem.height);
        assert_eq!(loaded.tiers, sem.tiers);
        assert_eq!(loaded.planes.len(), sem.planes.len());
        assert_eq!(loaded.faces.len(), sem.faces.len());
        assert_eq!(loaded.classes, sem.classes);
        for (a, b) in loaded.planes.iter().zip(&sem.planes) {
            assert_eq!(a.kind, b.kind);
            assert_eq!(a.tier, b.tier);
            assert_eq!(a.alpha, b.alpha);
        }
        if let Some(p) = file(&key, "sem") {
            let _ = fs::remove_file(p);
        }
    }
}
