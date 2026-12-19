//! Private SAM 3 transport. Bind the worker to loopback and forward it over SSH.
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::{Click, Encoded, INPUT, MASK_SIDE, Sam3, disk};
use candle_core::Tensor;
use serde::{Deserialize, Serialize};

const CONTROL_LIMIT: usize = 16 * 1024;
const RESPONSE_LIMIT: usize = 32 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(9 * 60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_POLL: Duration = Duration::from_micros(250);
const CANCEL_FRAME: [u8; 4] = [0; 4];
const MEMORY_EMBEDDINGS: usize = 8;
const TRACKER_FEATURES_KEPT: usize = 4;
const DISK_PHOTO_NAMES: usize = 4096;
const DISK_EMBEDDINGS: usize = 48;
const DISK_EMBEDDING_BYTES: u64 = 512 << 20;
pub const ENV: &str = "LIGHTCRAFT_SAM3_REMOTE";
pub const EMBED_CACHE_ENV: &str = "FILMLAB_SAM3_EMBED_CACHE_DIR";
pub const CANCELLED: &str = "SAM 3 cancelled";
pub const NEEDS_IMAGE: &str = "SAM 3 needs the image";

#[derive(Clone, Serialize, Deserialize)]
pub enum Operation {
    Prepare,
    Clicks(Vec<[f32; 3]>),
    ClicksMulti(Vec<[f32; 3]>),
    Prompt {
        clicks: Vec<[f32; 3]>,
        box_rect: Option<[f32; 4]>,
    },
    Text(String),
    TextInstances {
        text: String,
        threshold: f32,
        refine_with_tracker: bool,
        #[serde(default)]
        exclude: Option<String>,
    },
    Keyed {
        photo_key: u64,
        operation: Box<Operation>,
    },
    HoverPoint([f32; 2]),
}

impl Operation {
    pub fn keyed(self, photo_key: u64) -> Operation {
        Operation::Keyed { photo_key, operation: Box::new(self) }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cached<T> {
    Ready(T),
    NeedsImage,
}

#[derive(Debug)]
enum Answer {
    Response(Response),
    Hover(Vec<u8>),
    NeedsImage,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstancePayload {
    pub box_norm: [f32; 4],
    pub score: f32,
    pub logits: Vec<f32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Response {
    Mask(Option<Vec<f32>>),
    Multi {
        best: usize,
        masks: Vec<Vec<f32>>,
    },
    Instances {
        merged: Option<Vec<f32>>,
        #[serde(default)]
        excluded: Option<Vec<f32>>,
        boxes: Vec<[f32; 4]>,
        instances: Vec<InstancePayload>,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub width: usize,
    pub height: usize,
    pub temporary: bool,
    pub operation: Operation,
}

fn valid_clicks(clicks: &[[f32; 3]], require_positive: bool) -> bool {
    clicks.len() <= 64
        && clicks.iter().all(|c| {
            c.iter().all(|v| v.is_finite()) && (0.0..=1.0).contains(&c[0]) && (0.0..=1.0).contains(&c[1]) && (c[2] == 0.0 || c[2] == 1.0)
        })
        && (!require_positive || clicks.iter().any(|c| c[2] == 1.0))
}

fn valid_box(b: [f32; 4]) -> bool {
    b.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)) && (b[2] - b[0]).abs() > 1e-4 && (b[3] - b[1]).abs() > 1e-4
}

fn has_phrase(text: &str) -> bool {
    text.len() <= 4096 && text.split([',', ';']).any(|p| !p.trim().is_empty())
}

fn valid_operation(operation: &Operation) -> bool {
    match operation {
        Operation::Prepare => true,
        Operation::Text(text) => has_phrase(text),
        Operation::TextInstances { text, threshold, .. } => has_phrase(text) && threshold.is_finite() && (0.05..=0.98).contains(threshold),
        Operation::Clicks(clicks) | Operation::ClicksMulti(clicks) => !clicks.is_empty() && valid_clicks(clicks, true),
        Operation::Prompt { clicks, box_rect } => {
            (!clicks.is_empty() || box_rect.is_some()) && valid_clicks(clicks, box_rect.is_none()) && box_rect.is_none_or(valid_box)
        }
        Operation::HoverPoint(point) => point.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)),
        Operation::Keyed { operation, .. } => !matches!(**operation, Operation::Keyed { .. }) && valid_operation(operation),
    }
}

impl Request {
    pub fn validate(&self) -> Result<(), String> {
        if self.width > INPUT || self.height > INPUT || (self.width == 0) != (self.height == 0) {
            return Err("invalid SAM image dimensions".into());
        }
        if self.temporary && self.width == 0 {
            return Err("detail pass requires an image".into());
        }
        if self.temporary && matches!(self.operation, Operation::Keyed { .. }) {
            return Err("a detail pass is never kept under a photo key".into());
        }
        if !valid_operation(&self.operation) {
            return Err("invalid SAM prompt".into());
        }
        Ok(())
    }
}

pub fn configured() -> Option<String> {
    std::env::var(ENV).ok().filter(|v| !v.trim().is_empty())
}

pub fn read_frame(reader: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut size = [0; 4];
    reader.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if size > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "SAM frame exceeds limit"));
    }
    let mut data = vec![0; size];
    reader.read_exact(&mut data)?;
    Ok(data)
}

fn write_frame(writer: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let size = u32::try_from(data.len()).map_err(io::Error::other)?;
    writer.write_all(&size.to_be_bytes())?;
    writer.write_all(data)
}

/// Why a request got no answer: the worker's connection ended, or the worker answered with an error.
#[derive(Debug)]
pub enum Failure {
    Closed(String),
    Refused(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Closed(why) | Failure::Refused(why) => f.write_str(why),
        }
    }
}

impl From<String> for Failure {
    fn from(why: String) -> Failure {
        Failure::Refused(why)
    }
}

impl From<&str> for Failure {
    fn from(why: &str) -> Failure {
        Failure::Refused(why.into())
    }
}

impl Failure {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Failure::Refused(why) if why == CANCELLED)
    }

    pub fn needs_image(&self) -> bool {
        matches!(self, Failure::Refused(why) if why == NEEDS_IMAGE)
    }
}

fn closed(error: io::Error) -> Failure {
    Failure::Closed(error.to_string())
}

/// How a worker's session with its one client ended without an error.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Idle,
    Hangup,
}

pub struct Client {
    stream: TcpStream,
    pub key: Option<u64>,
}

impl Client {
    pub fn connect(endpoint: &str) -> Result<Self, String> {
        let address: SocketAddr = endpoint.parse().map_err(|e| format!("SAM endpoint must be an IP:port: {e}"))?;
        if !address.ip().is_loopback() {
            return Err("SAM endpoint must be loopback; use an SSH tunnel for remote access".into());
        }
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).map_err(|e| e.to_string())?;
        stream.set_read_timeout(Some(TIMEOUT)).map_err(|e| e.to_string())?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT)).map_err(|e| e.to_string())?;
        Ok(Self { stream, key: None })
    }

    pub fn canceller(&self) -> Result<Canceller, String> {
        Ok(Canceller { stream: self.stream.try_clone().map_err(|e| e.to_string())? })
    }

    pub fn request(&mut self, request: &Request, rgb: &[u8]) -> Result<Option<Vec<f32>>, String> {
        match self.request_response(request, rgb).map_err(|e| e.to_string())? {
            Response::Mask(m) => Ok(m),
            Response::Multi { best, mut masks } => Ok(if best < masks.len() { Some(masks.swap_remove(best)) } else { masks.into_iter().next() }),
            Response::Instances { merged, .. } => Ok(merged),
        }
    }

    pub fn request_response(&mut self, request: &Request, rgb: &[u8]) -> Result<Response, Failure> {
        match self.exchange(request, rgb)? {
            Answer::Response(response) => Ok(response),
            Answer::Hover(mask) => Ok(Response::Mask(Some(mask.into_iter().map(logit_of_level).collect()))),
            Answer::NeedsImage => Err(Failure::Refused(NEEDS_IMAGE.into())),
        }
    }

    pub fn request_cached(&mut self, photo_key: u64, operation: Operation) -> Result<Cached<Response>, Failure> {
        match self.request_response(&Request::by_key(photo_key, operation), &[]) {
            Err(failure) if failure.needs_image() => Ok(Cached::NeedsImage),
            answered => answered.map(Cached::Ready),
        }
    }

    pub fn has_embedding(&mut self, photo_key: u64) -> Result<bool, Failure> {
        Ok(matches!(self.request_cached(photo_key, Operation::Prepare)?, Cached::Ready(_)))
    }

    pub fn hover_point(&mut self, photo_key: u64, point: [f32; 2]) -> Result<Cached<Vec<u8>>, Failure> {
        match self.exchange(&Request::by_key(photo_key, Operation::HoverPoint(point)), &[])? {
            Answer::Hover(mask) => Ok(Cached::Ready(mask)),
            Answer::NeedsImage => Ok(Cached::NeedsImage),
            Answer::Response(_) => Err("SAM answered a hover with a mask of logits".into()),
        }
    }

    fn exchange(&mut self, request: &Request, rgb: &[u8]) -> Result<Answer, Failure> {
        request.validate()?;
        if rgb.len() != request.width * request.height * 3 {
            return Err("SAM RGB buffer size does not match dimensions".into());
        }
        let bytes = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        write_frame(&mut self.stream, &bytes).map_err(closed)?;
        write_frame(&mut self.stream, rgb).map_err(closed)?;
        let response = read_frame(&mut self.stream, RESPONSE_LIMIT).map_err(closed)?;
        let answer = wire::decode(&response)??;
        let valid_mask = |v: &Vec<f32>| v.len() == MASK_SIDE * MASK_SIDE && v.iter().all(|n| n.is_finite());
        match &answer {
            Answer::Response(Response::Mask(Some(v))) if !valid_mask(v) => return Err("invalid SAM mask response".into()),
            Answer::Response(Response::Multi { masks, .. }) if masks.iter().any(|m| !valid_mask(m)) => return Err("invalid SAM multi-mask response".into()),
            Answer::Response(Response::Instances { merged, excluded, instances, .. })
                if merged.as_ref().is_some_and(|v| !valid_mask(v))
                    || excluded.as_ref().is_some_and(|v| !valid_mask(v))
                    || instances.iter().any(|i| !valid_mask(&i.logits)) =>
            {
                return Err("invalid SAM instance response".into());
            }
            Answer::Hover(mask) if mask.len() != MASK_SIDE * MASK_SIDE => return Err("invalid SAM hover response".into()),
            _ => {}
        }
        Ok(answer)
    }
}

impl Request {
    fn by_key(photo_key: u64, operation: Operation) -> Request {
        Request { width: 0, height: 0, temporary: false, operation: operation.keyed(photo_key) }
    }
}

fn logit_of_level(level: u8) -> f32 {
    let p = (f32::from(level) + 0.5) / 256.0;
    (p / (1.0 - p)).ln()
}

pub struct Canceller {
    stream: TcpStream,
}

impl Canceller {
    pub fn cancel(&self) -> io::Result<()> {
        (&self.stream).write_all(&CANCEL_FRAME)
    }

    pub fn hang_up(&self) -> io::Result<()> {
        self.stream.shutdown(Shutdown::Both)
    }
}

pub fn image_key(width: usize, height: usize, rgb: &[u8]) -> u128 {
    let lane = |seed: u64| {
        let mut hasher = DefaultHasher::new();
        (seed, width, height, rgb).hash(&mut hasher);
        hasher.finish()
    };
    (u128::from(lane(0x243F_6A88_85A3_08D3)) << 64) | u128::from(lane(0x1319_8A2E_0370_7344))
}

struct Embedding {
    key: u128,
    photos: Vec<u64>,
    encoded: Encoded,
}

#[derive(Default)]
struct Embeddings {
    recent: VecDeque<Embedding>,
}

impl Embeddings {
    fn current(&mut self) -> Option<&mut Encoded> {
        self.recent.front_mut().map(|e| &mut e.encoded)
    }

    fn promote(&mut self, key: u128) -> bool {
        self.promote_first(|e| e.key == key)
    }

    fn promote_photo(&mut self, photo: u64) -> bool {
        self.promote_first(|e| e.photos.contains(&photo))
    }

    fn promote_first(&mut self, matches: impl Fn(&Embedding) -> bool) -> bool {
        let Some(position) = self.recent.iter().position(matches) else { return false };
        if position > 0
            && let Some(entry) = self.recent.remove(position)
        {
            self.recent.push_front(entry);
            self.release_distant_heads();
        }
        true
    }

    fn insert(&mut self, key: u128, encoded: Encoded) {
        self.recent.push_front(Embedding { key, photos: Vec::new(), encoded });
        self.recent.truncate(MEMORY_EMBEDDINGS);
        self.release_distant_heads();
    }

    fn name_current(&mut self, photo: u64) {
        for e in &mut self.recent {
            e.photos.retain(|p| *p != photo);
        }
        if let Some(front) = self.recent.front_mut() {
            front.photos.push(photo);
        }
    }

    fn release_distant_heads(&mut self) {
        for (rank, e) in self.recent.iter_mut().enumerate() {
            if rank > 0 {
                e.encoded.release_detector_features();
            }
            if rank >= TRACKER_FEATURES_KEPT {
                e.encoded.release_tracker_features();
            }
        }
    }
}

struct DiskEmbeddings {
    dir: PathBuf,
    max_files: usize,
    max_bytes: u64,
}

impl DiskEmbeddings {
    fn configured() -> Option<Self> {
        Some(Self { dir: disk::cache_dir(EMBED_CACHE_ENV, "sam3_embed")?, max_files: DISK_EMBEDDINGS, max_bytes: DISK_EMBEDDING_BYTES })
    }

    fn path(&self, tag: &str, key: u128) -> PathBuf {
        self.dir.join(format!("{tag}-{key:032x}.{}", disk::STORED_TENSORS))
    }

    fn load(&self, tag: &str, key: u128) -> Option<Tensor> {
        let path = self.path(tag, key);
        let backbone = candle_core::safetensors::load(&path, &candle_core::Device::Cpu).ok()?.remove("backbone");
        if backbone.is_none() {
            let _ = std::fs::remove_file(&path);
        }
        disk::mark_used(&path);
        backbone
    }

    fn store(&self, tag: &str, key: u128, backbone: &Tensor) -> Result<(), String> {
        let written = disk::replace_atomically(&self.dir, &format!("{key:032x}"), &self.path(tag, key), |partial| {
            backbone.to_device(&candle_core::Device::Cpu).and_then(|t| t.save_safetensors("backbone", partial)).map_err(|e| e.to_string())
        });
        self.trim();
        written
    }

    fn trim(&self) {
        disk::keep_newest(&self.dir, self.max_files, self.max_bytes);
    }

    fn photo_path(&self, tag: &str, photo: u64) -> PathBuf {
        self.dir.join(format!("{tag}-{photo:016x}.{}", disk::PHOTO_NAME))
    }

    fn load_photo(&self, tag: &str, photo: u64) -> Option<(u128, Tensor)> {
        let path = self.photo_path(tag, photo);
        let key = std::fs::read(&path).ok().and_then(|bytes| bytes.try_into().ok()).map(u128::from_le_bytes);
        let backbone = key.and_then(|key| self.load(tag, key));
        match backbone {
            Some(_) => disk::mark_used(&path),
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
        Some((key?, backbone?))
    }

    fn store_photo(&self, tag: &str, photo: u64, key: u128) -> Result<(), String> {
        let written = disk::replace_atomically(&self.dir, &format!("{photo:016x}"), &self.photo_path(tag, photo), |partial| {
            std::fs::write(partial, key.to_le_bytes()).map_err(|e| e.to_string())
        });
        disk::keep_newest_of(&self.dir, disk::PHOTO_NAME, DISK_PHOTO_NAMES, u64::MAX);
        written
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Quiet,
    Cancel,
    Hangup,
}

fn watch_for_cancel(stream: &TcpStream, finished: &AtomicBool, cancel: &AtomicBool) -> Signal {
    let mut head = [0u8; 4];
    while !finished.load(Ordering::Acquire) {
        let signal = match stream.peek(&mut head) {
            Ok(0) => Signal::Hangup,
            Ok(4) if head == CANCEL_FRAME => {
                let mut reader = stream;
                if reader.read_exact(&mut head).is_ok() { Signal::Cancel } else { Signal::Hangup }
            }
            Ok(4) => return Signal::Quiet,
            Ok(_) => {
                std::thread::sleep(CANCEL_POLL);
                continue;
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => continue,
            Err(_) => Signal::Hangup,
        };
        cancel.store(true, Ordering::Release);
        return signal;
    }
    Signal::Quiet
}

fn while_watching<T>(stream: &TcpStream, cancel: &AtomicBool, work: impl FnOnce() -> T) -> Result<(T, Signal), String> {
    let probe = stream.try_clone().map_err(|e| e.to_string())?;
    probe.set_read_timeout(Some(CANCEL_POLL)).map_err(|e| e.to_string())?;
    let finished = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| watch_for_cancel(&probe, &finished, cancel));
        let outcome = work();
        finished.store(true, Ordering::Release);
        let signal = watcher.join().map_err(|_| "SAM cancel watcher panicked".to_string())?;
        Ok((outcome, signal))
    })
}

enum Failed {
    Cancelled,
    Error(String),
}

impl From<crate::Error> for Failed {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::Cancelled => Failed::Cancelled,
            other => Failed::Error(other.to_string()),
        }
    }
}

impl From<String> for Failed {
    fn from(why: String) -> Self {
        Failed::Error(why)
    }
}

impl From<&str> for Failed {
    fn from(why: &str) -> Self {
        Failed::Error(why.into())
    }
}

#[derive(Default)]
struct Session {
    model: Option<Sam3>,
    embeddings: Embeddings,
    disk: Option<DiskEmbeddings>,
    unsaved: Option<(String, u128, Tensor)>,
    unsaved_photo: Option<(String, u64, u128)>,
}

impl Session {
    fn serve(&mut self, dir: &Path, device: &candle_core::Device, request: Request, rgb: &[u8], cancel: &AtomicBool) -> Result<Answer, Failed> {
        let Session { model, embeddings, disk, unsaved, unsaved_photo } = self;
        if model.is_none() {
            *model = Some(Sam3::load_on(dir, device.clone())?);
        }
        let m = model.as_mut().ok_or("SAM model unavailable")?;
        let (photo, operation) = match request.operation {
            Operation::Keyed { photo_key, operation } => (Some(photo_key), *operation),
            operation => (None, operation),
        };
        let mut temporary = None;
        if request.width > 0 && request.temporary {
            temporary = Some(m.encode_cancellable(rgb, request.width, request.height, cancel)?);
        } else if request.width > 0 {
            let key = image_key(request.width, request.height, rgb);
            if !embeddings.promote(key) {
                let tag = m.embedding_tag();
                let stored = disk.as_ref().and_then(|d| d.load(&tag, key)).and_then(|backbone| m.encoded_from_backbone(backbone).ok());
                let encoded = match stored {
                    Some(encoded) => encoded,
                    None => {
                        let encoded = m.encode_cancellable(rgb, request.width, request.height, cancel)?;
                        *unsaved = disk.is_some().then(|| (tag, key, encoded.backbone().clone()));
                        encoded
                    }
                };
                embeddings.insert(key, encoded);
            }
            if let Some(photo) = photo {
                embeddings.name_current(photo);
                *unsaved_photo = disk.is_some().then(|| (m.embedding_tag(), photo, key));
            }
        } else if let Some(photo) = photo
            && !embeddings.promote_photo(photo)
        {
            let tag = m.embedding_tag();
            let stored = disk.as_ref().and_then(|d| d.load_photo(&tag, photo)).and_then(|(key, backbone)| Some((key, m.encoded_from_backbone(backbone).ok()?)));
            let Some((key, encoded)) = stored else { return Ok(Answer::NeedsImage) };
            embeddings.insert(key, encoded);
            embeddings.name_current(photo);
        }
        if cancel.load(Ordering::Acquire) {
            return Err(Failed::Cancelled);
        }
        let enc = if request.temporary { temporary.as_mut() } else { embeddings.current() }.ok_or("SAM image cache empty")?;
        Ok(predict(m, enc, operation)?)
    }

    fn save(&mut self) {
        if let (Some(disk), Some((tag, key, backbone))) = (&self.disk, self.unsaved.take())
            && let Err(why) = disk.store(&tag, key, &backbone)
        {
            eprintln!("SAM3 embedding cache write failed: {why}");
        }
        if let (Some(disk), Some((tag, photo, key))) = (&self.disk, self.unsaved_photo.take())
            && let Err(why) = disk.store_photo(&tag, photo, key)
        {
            eprintln!("SAM3 photo key write failed: {why}");
        }
    }
}

pub fn text_logits(model: &mut Sam3, enc: &mut Encoded, text: &str) -> Result<Option<Vec<f32>>, String> {
    let mut merged: Option<Vec<f32>> = None;
    for phrase in text.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
        if let Some(p) = model.segment_text(enc, phrase, 0.5).map_err(|e| e.to_string())? {
            if let Some(m) = &mut merged {
                for (a, b) in m.iter_mut().zip(p.logits) {
                    *a = a.max(b);
                }
            } else {
                merged = Some(p.logits);
            }
        }
    }
    Ok(merged)
}

fn text_instances(
    model: &mut Sam3,
    enc: &mut Encoded,
    text: &str,
    threshold: f32,
    refine_with_tracker: bool,
    exclude: Option<&str>,
) -> Result<Response, String> {
    let mut merged: Option<Vec<f32>> = None;
    let mut boxes: Vec<[f32; 4]> = Vec::new();
    let mut instances: Vec<InstancePayload> = Vec::new();
    for phrase in text.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
        if let Some((pred, insts)) = model
            .segment_text_instances(enc, phrase, threshold, refine_with_tracker)
            .map_err(|e| e.to_string())?
        {
            if let Some(m) = &mut merged {
                for (a, b) in m.iter_mut().zip(pred.logits) {
                    *a = a.max(b);
                }
            } else {
                merged = Some(pred.logits);
            }
            for inst in insts {
                boxes.push(inst.box_norm);
                if instances.len() < 6 {
                    instances.push(InstancePayload { box_norm: inst.box_norm, score: inst.score, logits: inst.logits });
                }
            }
        }
    }
    let mut excl_merged: Option<Vec<f32>> = None;
    if merged.is_some()
        && let Some(excl_text) = exclude
    {
        for phrase in excl_text.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
            if let Some(p) = model.segment_text(enc, phrase, 0.36).map_err(|e| e.to_string())? {
                if let Some(em) = &mut excl_merged {
                    for (a, b) in em.iter_mut().zip(p.logits) {
                        *a = a.max(b);
                    }
                } else {
                    excl_merged = Some(p.logits);
                }
            }
        }
    }
    Ok(Response::Instances { merged, excluded: excl_merged, boxes, instances })
}

fn predict(model: &mut Sam3, enc: &mut Encoded, operation: Operation) -> Result<Answer, String> {
    match operation {
        Operation::HoverPoint([x, y]) => Ok(Answer::Hover(model.hover_mask(enc, x, y).map_err(|e| e.to_string())?)),
        Operation::Keyed { .. } => Err("a keyed request cannot hold another".into()),
        operation => predict_response(model, enc, operation).map(Answer::Response),
    }
}

fn predict_response(model: &mut Sam3, enc: &mut Encoded, operation: Operation) -> Result<Response, String> {
    match operation {
        Operation::Prepare => {
            model.prepare_clicks(enc).map_err(|e| e.to_string())?;
            Ok(Response::Mask(None))
        }
        Operation::Text(text) => Ok(Response::Mask(text_logits(model, enc, &text)?)),
        Operation::TextInstances { text, threshold, refine_with_tracker, exclude } => {
            text_instances(model, enc, &text, threshold, refine_with_tracker, exclude.as_deref())
        }
        Operation::Clicks(points) => {
            let clicks: Vec<_> = points.into_iter().map(|p| Click { x: p[0], y: p[1], positive: p[2] == 1.0 }).collect();
            Ok(Response::Mask(Some(model.segment_clicks(enc, &clicks).map_err(|e| e.to_string())?.logits)))
        }
        Operation::ClicksMulti(points) => {
            let clicks: Vec<_> = points.into_iter().map(|p| Click { x: p[0], y: p[1], positive: p[2] == 1.0 }).collect();
            let multi = model.segment_clicks_multi(enc, &clicks).map_err(|e| e.to_string())?;
            Ok(Response::Multi {
                best: multi.best,
                masks: multi.candidates.into_iter().map(|p| p.logits).collect(),
            })
        }
        Operation::Prompt { clicks, box_rect } => {
            let clicks: Vec<_> = clicks.into_iter().map(|p| Click { x: p[0], y: p[1], positive: p[2] == 1.0 }).collect();
            Ok(Response::Mask(Some(
                model.segment_prompt(enc, &clicks, box_rect).map_err(|e| e.to_string())?.logits,
            )))
        }
        Operation::Keyed { .. } | Operation::HoverPoint(_) => Err("not a mask request".into()),
    }
}

fn next_control(stream: &mut TcpStream) -> Result<Result<Vec<u8>, End>, String> {
    match read_frame(stream, CONTROL_LIMIT) {
        Ok(frame) => Ok(Ok(frame)),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(Err(End::Idle)),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(Err(End::Hangup)),
        Err(e) => Err(e.to_string()),
    }
}

fn serve_client(stream: &mut TcpStream, dir: &Path, device: candle_core::Device, idle: Duration) -> Result<End, String> {
    stream.set_read_timeout(Some(idle)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT)).map_err(|e| e.to_string())?;
    let mut session = Session { disk: DiskEmbeddings::configured(), ..Session::default() };
    loop {
        let frame = match next_control(stream)? {
            Ok(frame) => frame,
            Err(end) => return Ok(end),
        };
        if frame.is_empty() {
            continue;
        }
        let request: Request = serde_json::from_slice(&frame).map_err(|e| e.to_string())?;
        request.validate()?;
        let rgb = read_frame(stream, request.width * request.height * 3).map_err(|e| e.to_string())?;
        if rgb.len() != request.width * request.height * 3 {
            return Err("invalid RGB payload".into());
        }
        let started = std::time::Instant::now();
        let (width, height, temporary) = (request.width, request.height, request.temporary);
        let cancel = AtomicBool::new(false);
        let (outcome, signal) = while_watching(stream, &cancel, || session.serve(dir, &device, request, &rgb, &cancel))?;
        stream.set_read_timeout(Some(idle)).map_err(|e| e.to_string())?;
        let result = match outcome {
            Ok(answer) => Ok(answer),
            Err(Failed::Cancelled) => Err(CANCELLED.to_string()),
            Err(Failed::Error(why)) => Err(why),
        };
        eprintln!(
            "SAM3 Metal request elapsed={:.3}s image={width}x{height} detail={temporary} success={} signal={signal:?}",
            started.elapsed().as_secs_f64(),
            result.is_ok(),
        );
        if signal == Signal::Hangup {
            return Ok(End::Hangup);
        }
        write_frame(stream, &wire::encode(&result)).map_err(|e| e.to_string())?;
        session.save();
        if result.as_ref().is_err_and(|why| why != CANCELLED) {
            return Err("SAM inference failed; session released".into());
        }
    }
}

/// Serves one client's SAM requests until it hangs up or leaves the worker idle for `idle`; then returns, so the
/// process exits and gives its GPU memory back even when the app that started it is gone.
pub fn serve(address: SocketAddr, dir: &Path, device: candle_core::Device, idle: Duration) -> Result<(), String> {
    if !address.ip().is_loopback() || !device.is_metal() {
        return Err("SAM worker requires a loopback address and a Metal device".into());
    }
    if !crate::is_model_dir(dir) {
        return Err("SAM model files are missing".into());
    }
    let listener = TcpListener::bind(address).map_err(|e| e.to_string())?;
    eprintln!("SAM3 worker listening on {address}; device=Metal; idle unload={}s", idle.as_secs());
    let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
    drop(listener);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve_client(&mut stream, dir, device, idle)));
    match result {
        Ok(Ok(End::Idle)) => {
            eprintln!("SAM3 worker idle for {}s; exiting", idle.as_secs());
            Ok(())
        }
        Ok(Ok(End::Hangup)) => Ok(()),
        Ok(Err(error)) => Err(format!("session closed: {error}")),
        Err(_) => Err("session panicked; model released".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(client_side: impl FnOnce(TcpStream) + Send + 'static) -> Result<(End, Duration), String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let address = listener.local_addr().map_err(|e| e.to_string())?;
        let client = std::thread::spawn(move || {
            if let Ok(stream) = TcpStream::connect(address) {
                client_side(stream);
            }
        });
        let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
        let started = std::time::Instant::now();
        let end = serve_client(&mut stream, Path::new("/nonexistent"), candle_core::Device::Cpu, Duration::from_millis(80));
        let took = started.elapsed();
        client.join().map_err(|_| "client thread panicked".to_string())?;
        Ok((end?, took))
    }

    #[test]
    fn a_silent_client_ends_the_session_as_idle() {
        let ended = session(|stream| {
            std::thread::sleep(Duration::from_millis(400));
            drop(stream);
        });
        assert!(matches!(ended, Ok((End::Idle, took)) if took < Duration::from_millis(300)), "{ended:?}");
    }

    #[test]
    fn a_client_that_hangs_up_ends_the_session_cleanly() {
        assert!(matches!(session(drop), Ok((End::Hangup, _))));
    }

    #[test]
    fn a_cancel_that_arrives_after_its_answer_is_ignored() {
        let ended = session(|mut stream| {
            let _ = stream.write_all(&CANCEL_FRAME);
            std::thread::sleep(Duration::from_millis(20));
        });
        assert!(matches!(ended, Ok((End::Hangup, _))), "{ended:?}");
    }

    fn socket_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_read_timeout(Some(CANCEL_POLL)).unwrap();
        (client, server)
    }

    #[test]
    fn a_cancel_frame_stops_the_work_and_is_consumed() {
        let (client, server) = socket_pair();
        let canceller = Client { stream: client, key: None }.canceller().unwrap();
        let (finished, cancel) = (AtomicBool::new(false), AtomicBool::new(false));
        canceller.cancel().unwrap();
        assert_eq!(watch_for_cancel(&server, &finished, &cancel), Signal::Cancel);
        assert!(cancel.load(Ordering::Acquire));
        let mut rest = [0u8; 1];
        assert!(server.peek(&mut rest).is_err(), "the cancel frame stays queued");
    }

    #[test]
    fn hanging_up_stops_the_work() {
        let (client, server) = socket_pair();
        let canceller = Client { stream: client, key: None }.canceller().unwrap();
        let (finished, cancel) = (AtomicBool::new(false), AtomicBool::new(false));
        canceller.hang_up().unwrap();
        assert_eq!(watch_for_cancel(&server, &finished, &cancel), Signal::Hangup);
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn a_queued_request_is_left_for_the_session() {
        let (mut client, server) = socket_pair();
        let (finished, cancel) = (AtomicBool::new(false), AtomicBool::new(false));
        write_frame(&mut client, b"{}").unwrap();
        assert_eq!(watch_for_cancel(&server, &finished, &cancel), Signal::Quiet);
        assert!(!cancel.load(Ordering::Acquire));
        let mut reader = &server;
        assert_eq!(read_frame(&mut reader, CONTROL_LIMIT).unwrap(), b"{}");
    }

    #[test]
    fn the_watcher_stops_when_the_work_finishes() {
        let (_client, server) = socket_pair();
        let cancel = AtomicBool::new(false);
        let ((), signal) = while_watching(&server, &cancel, || std::thread::sleep(Duration::from_millis(30))).unwrap();
        assert_eq!(signal, Signal::Quiet);
        assert!(!cancel.load(Ordering::Acquire));
    }

    #[test]
    fn image_keys_follow_every_pixel_and_the_size() {
        let mut rgb: Vec<u8> = (0..(64 * 48 * 3)).map(|i| (i * 7 % 251) as u8).collect();
        let key = image_key(64, 48, &rgb);
        assert_eq!(key, image_key(64, 48, &rgb.clone()));
        assert_ne!(key, image_key(48, 64, &rgb));
        rgb[64 * 48 * 3 - 1] ^= 1;
        assert_ne!(key, image_key(64, 48, &rgb));
    }

    fn encoded(value: f32) -> Encoded {
        let backbone = Tensor::full(value, (1, 2, 3, 3), &candle_core::Device::Cpu).unwrap();
        let heads = crate::tracker::Features { keys: backbone.clone(), grid: (3, 3), s0: backbone.clone(), s1: backbone.clone() };
        Encoded { backbone, tracker: Some(heads), detector: None }
    }

    fn backbone_value(e: &mut Embeddings) -> f32 {
        e.current().map(|enc| enc.backbone.flatten_all().unwrap().to_vec1::<f32>().unwrap()[0]).unwrap_or(-1.0)
    }

    fn click_heads(e: &Embeddings) -> Vec<bool> {
        e.recent.iter().map(|entry| entry.encoded.has_tracker_features()).collect()
    }

    #[test]
    fn the_four_most_recent_photos_keep_their_click_heads() {
        let mut e = Embeddings::default();
        for key in 0..6u128 {
            e.insert(key, encoded(key as f32));
        }
        assert_eq!(click_heads(&e), [true, true, true, true, false, false]);
        assert!(e.promote(3));
        assert_eq!(click_heads(&e), [true, true, true, true, false, false], "a revisit within four photos keeps every head");
        assert!(e.promote(0));
        assert_eq!(backbone_value(&mut e), 0.0);
        assert_eq!(click_heads(&e), [false, true, true, true, false, false]);
    }

    #[test]
    fn a_photo_key_follows_its_latest_pixels() {
        let mut e = Embeddings::default();
        e.insert(1, encoded(1.0));
        e.name_current(10);
        e.insert(2, encoded(2.0));
        e.name_current(20);
        assert!(e.promote_photo(10));
        assert_eq!(backbone_value(&mut e), 1.0);
        e.insert(3, encoded(3.0));
        e.name_current(10);
        assert!(e.promote(1) && e.promote_photo(10));
        assert_eq!(backbone_value(&mut e), 3.0);
        assert!(e.promote_photo(20) && !e.promote_photo(99));
        assert_eq!(backbone_value(&mut e), 2.0);
    }

    #[test]
    fn keyed_requests_are_checked_like_their_operation() {
        let request = |temporary: bool, operation: Operation| Request { width: 4, height: 4, temporary, operation };
        assert!(request(false, Operation::HoverPoint([0.5, 1.0]).keyed(7)).validate().is_ok());
        assert!(request(false, Operation::Clicks(vec![[0.5, 0.5, 1.0]]).keyed(7)).validate().is_ok());
        assert!(request(false, Operation::HoverPoint([0.5, 1.5]).keyed(7)).validate().is_err());
        assert!(request(false, Operation::HoverPoint([f32::NAN, 0.5])).validate().is_err());
        assert!(request(false, Operation::Clicks(vec![[0.5, 0.5, 0.0]]).keyed(7)).validate().is_err(), "a keyed prompt still needs a positive click");
        assert!(request(false, Operation::Prepare.keyed(7).keyed(8)).validate().is_err());
        assert!(request(true, Operation::Prepare.keyed(7)).validate().is_err());
    }

    #[test]
    fn recent_embeddings_come_back_without_encoding() {
        let mut e = Embeddings::default();
        for key in 0..MEMORY_EMBEDDINGS as u128 {
            e.insert(key, encoded(key as f32));
        }
        assert!(e.promote(0));
        assert_eq!(backbone_value(&mut e), 0.0);
        e.insert(100, encoded(100.0));
        assert!(!e.promote(1), "the least recently used embedding leaves first");
        assert!(e.promote(0) && e.promote(2) && e.promote(100));
        assert_eq!(backbone_value(&mut e), 100.0);
        assert_eq!(e.recent.len(), MEMORY_EMBEDDINGS);
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lc-sam3-embed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn stored_embeddings_round_trip_bit_for_bit() {
        let disk = DiskEmbeddings { dir: scratch_dir("trip"), max_files: 4, max_bytes: 1 << 30 };
        let backbone = Tensor::randn(0f32, 1f32, (1, 4, 5, 5), &candle_core::Device::Cpu).unwrap().to_dtype(candle_core::DType::F16).unwrap();
        assert!(disk.load("tag", 7).is_none());
        disk.store("tag", 7, &backbone).unwrap();
        let back = disk.load("tag", 7).unwrap();
        assert_eq!(back.dtype(), candle_core::DType::F16);
        assert_eq!(back.dims(), backbone.dims());
        let bits = |t: &Tensor| t.to_dtype(candle_core::DType::F32).unwrap().flatten_all().unwrap().to_vec1::<f32>().unwrap();
        assert_eq!(bits(&back), bits(&backbone));
        assert!(disk.load("other-model", 7).is_none(), "another model's embeddings never match");
        disk.store_photo("tag", 42, 7).unwrap();
        let (key, named) = disk.load_photo("tag", 42).unwrap();
        assert_eq!((key, bits(&named)), (7, bits(&backbone)));
        assert!(disk.load_photo("tag", 43).is_none() && disk.load_photo("other-model", 42).is_none());
        std::fs::remove_file(disk.path("tag", 7)).unwrap();
        assert!(disk.load_photo("tag", 42).is_none());
        assert!(!disk.photo_path("tag", 42).exists(), "a name whose embedding left is forgotten");
        let _ = std::fs::remove_dir_all(&disk.dir);
    }

    #[test]
    fn the_disk_cache_keeps_the_most_recent_within_its_limits() {
        let backbone = Tensor::zeros((1, 16, 8, 8), candle_core::DType::F16, &candle_core::Device::Cpu).unwrap();
        let disk = DiskEmbeddings { dir: scratch_dir("trim"), max_files: 3, max_bytes: 1 << 30 };
        for key in 0..5u128 {
            disk.store("tag", key, &backbone).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
        let present: Vec<u128> = (0..5).filter(|k| disk.path("tag", *k).exists()).collect();
        assert_eq!(present, vec![2, 3, 4]);
        let size = std::fs::metadata(disk.path("tag", 4)).unwrap().len();
        let tight = DiskEmbeddings { dir: disk.dir.clone(), max_files: 10, max_bytes: size * 2 };
        tight.store("tag", 9, &backbone).unwrap();
        let present: Vec<u128> = [2, 3, 4, 9].into_iter().filter(|k| disk.path("tag", *k).exists()).collect();
        assert_eq!(present, vec![4, 9]);
        let _ = std::fs::remove_dir_all(&disk.dir);
    }

    #[test]
    fn a_request_to_a_worker_that_left_is_a_closed_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").ok();
        let address = listener.as_ref().and_then(|l| l.local_addr().ok()).map(|a| a.to_string()).unwrap_or_default();
        let mut client = Client::connect(&address).ok();
        drop(listener.and_then(|l| l.accept().ok()));
        let request = Request { width: 0, height: 0, temporary: false, operation: Operation::Prepare };
        let failure = client.as_mut().map(|c| c.request_response(&request, &[]));
        assert!(matches!(failure, Some(Err(Failure::Closed(_)))), "{failure:?}");
    }
}

/// The binary framing of a worker's `Result<Response, String>`: a tag byte (0 error text,
/// 1 mask, 2 multi-mask, 3 instances), then little-endian `u32` lengths and `f32` values.
mod wire {
    use super::{Answer, InstancePayload, Response};

    const ERR: u8 = 0;
    const MASK: u8 = 1;
    const MULTI: u8 = 2;
    const INSTANCES: u8 = 3;
    const HOVER: u8 = 4;
    const NEEDS_IMAGE: u8 = 5;

    pub fn encode(result: &Result<Answer, String>) -> Vec<u8> {
        let mut w = Writer::default();
        match result {
            Err(message) => {
                w.u8(ERR);
                w.u32(message.len());
                w.0.extend_from_slice(message.as_bytes());
            }
            Ok(Answer::Hover(levels)) => {
                w.u8(HOVER);
                w.u32(levels.len());
                w.0.extend_from_slice(levels);
            }
            Ok(Answer::NeedsImage) => w.u8(NEEDS_IMAGE),
            Ok(Answer::Response(Response::Mask(mask))) => {
                w.u8(MASK);
                w.optional(mask.as_deref());
            }
            Ok(Answer::Response(Response::Multi { best, masks })) => {
                w.u8(MULTI);
                w.u32(*best);
                w.u32(masks.len());
                masks.iter().for_each(|m| w.floats(m));
            }
            Ok(Answer::Response(Response::Instances { merged, excluded, boxes, instances })) => {
                w.u8(INSTANCES);
                w.optional(merged.as_deref());
                w.optional(excluded.as_deref());
                w.u32(boxes.len());
                boxes.iter().for_each(|b| w.raw(b));
                w.u32(instances.len());
                for i in instances {
                    w.raw(&i.box_norm);
                    w.raw(&[i.score]);
                    w.floats(&i.logits);
                }
            }
        }
        w.0
    }

    /// The worker's result, or why the bytes are not one.
    pub fn decode(bytes: &[u8]) -> Result<Result<Answer, String>, String> {
        let mut r = Reader(bytes);
        let result = match r.u8()? {
            ERR => {
                let n = r.u32()?;
                Err(String::from_utf8(r.take(n)?.to_vec()).map_err(|e| e.to_string())?)
            }
            MASK => Ok(Answer::Response(Response::Mask(r.optional()?))),
            MULTI => {
                let best = r.u32()?;
                let masks = (0..r.count(4)?).map(|_| r.floats()).collect::<Result<_, _>>()?;
                Ok(Answer::Response(Response::Multi { best, masks }))
            }
            HOVER => {
                let n = r.count(1)?;
                Ok(Answer::Hover(r.take(n)?.to_vec()))
            }
            NEEDS_IMAGE => Ok(Answer::NeedsImage),
            INSTANCES => {
                let merged = r.optional()?;
                let excluded = r.optional()?;
                let boxes = (0..r.count(16)?).map(|_| r.array()).collect::<Result<_, _>>()?;
                let instances = (0..r.count(24)?)
                    .map(|_| Ok(InstancePayload { box_norm: r.array()?, score: r.array::<1>()?[0], logits: r.floats()? }))
                    .collect::<Result<_, String>>()?;
                Ok(Answer::Response(Response::Instances { merged, excluded, boxes, instances }))
            }
            tag => return Err(format!("unknown SAM response tag {tag}")),
        };
        if !r.0.is_empty() {
            return Err("trailing bytes in SAM response".into());
        }
        Ok(result)
    }

    #[derive(Default)]
    struct Writer(Vec<u8>);

    impl Writer {
        fn u8(&mut self, v: u8) {
            self.0.push(v);
        }

        fn u32(&mut self, v: usize) {
            self.0.extend_from_slice(&u32::try_from(v).unwrap_or(u32::MAX).to_le_bytes());
        }

        fn raw(&mut self, values: &[f32]) {
            self.0.extend(values.iter().flat_map(|v| v.to_le_bytes()));
        }

        fn floats(&mut self, values: &[f32]) {
            self.u32(values.len());
            self.raw(values);
        }

        fn optional(&mut self, values: Option<&[f32]>) {
            self.u8(u8::from(values.is_some()));
            if let Some(v) = values {
                self.floats(v);
            }
        }
    }

    struct Reader<'a>(&'a [u8]);

    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
            if n > self.0.len() {
                return Err("truncated SAM response".into());
            }
            let (head, tail) = self.0.split_at(n);
            self.0 = tail;
            Ok(head)
        }

        fn u8(&mut self) -> Result<u8, String> {
            Ok(self.take(1)?[0])
        }

        fn u32(&mut self) -> Result<usize, String> {
            let b = self.take(4)?;
            Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
        }

        /// A length prefix, rejected when even `min_size` bytes per item would overrun the frame.
        fn count(&mut self, min_size: usize) -> Result<usize, String> {
            let n = self.u32()?;
            if n.saturating_mul(min_size) > self.0.len() {
                return Err("truncated SAM response".into());
            }
            Ok(n)
        }

        fn array<const N: usize>(&mut self) -> Result<[f32; N], String> {
            let b = self.take(N * 4)?;
            Ok(std::array::from_fn(|i| f32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]])))
        }

        fn floats(&mut self) -> Result<Vec<f32>, String> {
            let n = self.count(4)?;
            let (chunks, _) = self.take(n * 4)?.as_chunks::<4>();
            Ok(chunks.iter().map(|b| f32::from_le_bytes(*b)).collect())
        }

        fn optional(&mut self) -> Result<Option<Vec<f32>>, String> {
            match self.u8()? {
                0 => Ok(None),
                1 => Ok(Some(self.floats()?)),
                flag => Err(format!("invalid SAM option flag {flag}")),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn mask(seed: f32) -> Vec<f32> {
            (0..crate::MASK_SIDE * crate::MASK_SIDE).map(|i| (i as f32 * 0.37 + seed).sin() * 9.0).collect()
        }

        fn round_trip(result: Result<Response, String>) {
            round_trip_answer(result.map(Answer::Response));
        }

        fn round_trip_answer(result: Result<Answer, String>) {
            let decoded = decode(&encode(&result)).unwrap();
            assert_eq!(format!("{decoded:?}"), format!("{result:?}"));
        }

        #[test]
        fn every_response_survives_the_wire() {
            round_trip(Err("SAM model unavailable — ünïcode".into()));
            round_trip(Err(String::new()));
            round_trip_answer(Ok(Answer::NeedsImage));
            round_trip_answer(Ok(Answer::Hover((0..=255).cycle().take(crate::MASK_SIDE * crate::MASK_SIDE).collect())));
            round_trip(Ok(Response::Mask(None)));
            round_trip(Ok(Response::Mask(Some(mask(0.0)))));
            round_trip(Ok(Response::Multi { best: 2, masks: vec![mask(1.0), mask(2.0), mask(3.0)] }));
            round_trip(Ok(Response::Multi { best: 0, masks: Vec::new() }));
            round_trip(Ok(Response::Instances { merged: None, excluded: None, boxes: Vec::new(), instances: Vec::new() }));
            round_trip(Ok(Response::Instances {
                merged: Some(mask(4.0)),
                excluded: Some(mask(5.0)),
                boxes: vec![[0.1, 0.2, 0.3, 0.4], [0.0, 0.0, 1.0, 1.0]],
                instances: vec![InstancePayload { box_norm: [0.1, 0.2, 0.3, 0.4], score: 0.93, logits: mask(6.0) }],
            }));
        }

        #[test]
        fn floats_keep_their_exact_bits() {
            let odd = vec![f32::MIN_POSITIVE, -0.0, f32::MAX, 1.0e-42, f32::NAN, f32::NEG_INFINITY];
            let back = match decode(&encode(&Ok(Answer::Response(Response::Mask(Some(odd.clone())))))).unwrap() {
                Ok(Answer::Response(Response::Mask(Some(back)))) => back,
                _ => Vec::new(),
            };
            assert_eq!(back.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), odd.iter().map(|v| v.to_bits()).collect::<Vec<_>>());
        }

        #[test]
        fn malformed_frames_are_errors() {
            let good = encode(&Ok(Answer::Response(Response::Multi { best: 1, masks: vec![mask(0.0)] })));
            for cut in [0, 1, 5, 9, good.len() - 1] {
                assert!(decode(&good[..cut]).is_err(), "cut at {cut}");
            }
            let mut long = good.clone();
            long.push(0);
            assert!(decode(&long).is_err());
            assert!(decode(&[9]).is_err());
            assert!(decode(&[MASK, 2]).is_err());
            assert!(decode(&[MULTI, 0, 0, 0, 0, 255, 255, 255, 255]).is_err());
            assert!(decode(&[HOVER, 9, 0, 0, 0, 1, 2]).is_err());
            assert!(decode(&[NEEDS_IMAGE, 0]).is_err());
        }
    }
}
