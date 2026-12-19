//! SAM 3 (Segment Anything with Concepts, Meta, 2025) inference in pure Rust on candle.
//!
//! - **Point prompts** ([`Sam3::segment_clicks`]): positive and negative clicks select one
//!   object, via SAM 3's interactive (SAM 2 style) prompt encoder and mask decoder.
//! - **Text prompts** ([`Sam3::segment_text`]): a noun phrase ("the red car", "sky") selects
//!   every instance of that concept, via the CLIP text encoder and the DETR detector.
//!
//! The expensive part, the 32-layer ViT over the 1008 × 1008 input, runs once per image
//! ([`Sam3::encode`]); each click or prompt then reuses the [`Encoded`] features.
//!
//! On macOS the model runs on the GPU through Metal; elsewhere (for now) on the CPU. The
//! weights are not part of LightCraft: they are the `facebook/sam3` checkpoint (SAM License),
//! read from a directory the user downloads them to ([`Sam3::load`]).
//!
//! Ported from the Hugging Face `transformers` implementation (Apache-2.0); see `NOTICE`.
//! This crate is therefore licensed under the Apache License 2.0 only (not the MIT option of
//! the rest of LightCraft). No UI dependencies (L3).
//!
//! [`fetch`] downloads the model, only when the user asks for it (from configurable mirrors,
//! verified before use). Nothing in LightCraft requires the model: without it, AI masks report
//! that it isn't installed and everything else works.
//!
//! Modified work (Apache License 2.0, §4(b)): ported by the LightCraft contributors in 2026 from
//! the Python/PyTorch SAM 3 code of Hugging Face Transformers (`src/transformers/models/sam3` and `sam3_tracker`), Copyright The HuggingFace
//! Team and Meta Platforms, Inc.; translated to Rust on candle and restructured. See NOTICE.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

#[cfg(not(target_arch = "wasm32"))]
mod clip;
#[cfg(not(target_arch = "wasm32"))]
mod detector;
#[cfg(not(target_arch = "wasm32"))]
mod disk;
#[cfg(not(target_arch = "wasm32"))]
pub mod fetch;
#[cfg(not(target_arch = "wasm32"))]
mod fused;
#[cfg(target_os = "macos")]
mod metal;
pub mod mask;
#[cfg(not(target_arch = "wasm32"))]
mod neck;
#[cfg(not(target_arch = "wasm32"))]
mod nn;
#[cfg(not(target_arch = "wasm32"))]
pub mod remote;
pub mod tokenizer;
#[cfg(not(target_arch = "wasm32"))]
mod tracker;
#[cfg(not(target_arch = "wasm32"))]
mod vit;
#[cfg(not(target_arch = "wasm32"))]
mod weights;

#[cfg(not(target_arch = "wasm32"))]
use std::collections::{HashMap, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;

#[cfg(not(target_arch = "wasm32"))]
use candle_core::{DType, Device, Tensor};
#[cfg(not(target_arch = "wasm32"))]
use candle_nn::VarBuilder;

#[cfg(not(target_arch = "wasm32"))]
pub use detector::DetectedInstance;
#[cfg(not(target_arch = "wasm32"))]
pub use tracker::{Click, MultiPrediction};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("SAM 3 model: {0}")]
    Model(String),
    #[error("SAM 3 model files not found in {0} (expected model.safetensors, vocab.json, merges.txt)")]
    Missing(PathBuf),
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    Candle(#[from] candle_core::Error),
    #[error("SAM 3 cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Side of the square model input.
pub const INPUT: usize = 1008;
/// Side of the low-resolution masks the model predicts.
pub const MASK_SIDE: usize = 288;
#[cfg(not(target_arch = "wasm32"))]
const _: () = assert!(MASK_SIDE == tracker::LOW_RES && INPUT == vit::IMAGE);

/// The files of a model directory.
pub const WEIGHTS_FILE: &str = "model.safetensors";

/// Whether `dir` holds a usable checkpoint.
pub fn is_model_dir(dir: &Path) -> bool {
    dir.join(WEIGHTS_FILE).is_file() && dir.join("vocab.json").is_file() && dir.join("merges.txt").is_file()
}

#[cfg(not(target_arch = "wasm32"))]
/// The best device here: Metal on macOS (when a GPU is available), else the CPU.
pub fn best_device() -> Device {
    #[cfg(target_os = "macos")]
    if let Ok(d) = Device::new_metal(0) {
        return d;
    }
    Device::Cpu
}

#[cfg(not(target_arch = "wasm32"))]
pub const FULL_PRECISION_ENV: &str = "FILMLAB_SAM3_F32";

#[cfg(not(target_arch = "wasm32"))]
pub fn default_dtype(device: &Device) -> DType {
    if device.is_metal() && !std::env::var(FULL_PRECISION_ENV).is_ok_and(|v| v == "1") { DType::F16 } else { DType::F32 }
}

#[cfg(not(target_arch = "wasm32"))]
const PREPROCESS_VERSION: u32 = 1;

#[cfg(not(target_arch = "wasm32"))]
/// A loaded model. The vision backbone loads with it; the point and text heads load on first use.
pub struct Sam3 {
    dir: PathBuf,
    device: Device,
    dtype: DType,
    weights: Arc<weights::Weights>,
    backbone: vit::Vit,
    tracker_neck: Option<neck::Neck>,
    tracker: Option<tracker::Tracker>,
    detector: Option<detector::Detector>,
    tokenizer: Option<tokenizer::Tokenizer>,
    texts: TextCache,
}

#[cfg(not(target_arch = "wasm32"))]
/// Prompt features by phrase, so a repeated phrase skips the CLIP text encoder. The oldest
/// phrase leaves first once [`TextCache::CAPACITY`] are held.
#[derive(Default)]
struct TextCache {
    features: HashMap<String, detector::CachedText>,
    order: VecDeque<String>,
    stored: Option<StoredTexts>,
}

#[cfg(not(target_arch = "wasm32"))]
impl TextCache {
    const CAPACITY: usize = 64;

    fn persisted() -> Self {
        Self { stored: StoredTexts::configured(), ..Self::default() }
    }

    fn get(&self, phrase: &str) -> Option<detector::CachedText> {
        self.features.get(phrase).cloned()
    }

    fn insert(&mut self, phrase: &str, text: detector::CachedText) {
        if self.features.insert(phrase.to_owned(), text).is_some() {
            return;
        }
        self.order.push_back(phrase.to_owned());
        while self.order.len() > Self::CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.features.remove(&old);
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub const TEXT_CACHE_ENV: &str = "FILMLAB_SAM3_TEXT_CACHE_DIR";

#[cfg(not(target_arch = "wasm32"))]
struct StoredTexts {
    dir: PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl StoredTexts {
    const FILES: usize = 256;
    const BYTES: u64 = 64 << 20;
    const TOKENS: &str = "tokens";

    fn configured() -> Option<Self> {
        Some(Self { dir: disk::cache_dir(TEXT_CACHE_ENV, "sam3_text")? })
    }

    fn tokens(ids: &[u32], valid: &[bool]) -> Vec<u32> {
        ids.iter().zip(valid).map(|(&id, &real)| if real { id } else { u32::MAX }).collect()
    }

    fn key(tokens: &[u32]) -> u128 {
        let lane = |seed: u64| {
            let mut hasher = DefaultHasher::new();
            (seed, tokens).hash(&mut hasher);
            hasher.finish()
        };
        (u128::from(lane(0x452821E6_38D01377)) << 64) | u128::from(lane(0xBE5466CF_34E90C6C))
    }

    fn path(&self, tag: &str, tokens: &[u32]) -> PathBuf {
        self.dir.join(format!("{tag}-{:032x}.{}", Self::key(tokens), disk::STORED_TENSORS))
    }

    fn load(&self, tag: &str, tokens: &[u32], dtype: DType, device: &Device) -> Option<detector::CachedText> {
        let path = self.path(tag, tokens);
        let mut stored = candle_core::safetensors::load(&path, &Device::Cpu).ok()?;
        let same_tokens = stored.remove(Self::TOKENS).and_then(|t| t.to_vec1::<u32>().ok()).is_some_and(|t| t == tokens);
        let text = same_tokens.then(|| detector::CachedText::from_named(stored, dtype, device)).flatten();
        match text {
            Some(_) => disk::mark_used(&path),
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
        text
    }

    fn store(&self, tag: &str, tokens: &[u32], text: &detector::CachedText) -> std::result::Result<(), String> {
        let path = self.path(tag, tokens);
        let mut tensors: HashMap<String, Tensor> = text.named_tensors().map_err(|e| e.to_string())?.into_iter().map(|(name, t)| (name.to_owned(), t)).collect();
        tensors.insert(Self::TOKENS.to_owned(), Tensor::new(tokens, &Device::Cpu).map_err(|e| e.to_string())?);
        let written = disk::replace_atomically(&self.dir, &format!("{:032x}", Self::key(tokens)), &path, |partial| {
            candle_core::safetensors::save(&tensors, partial).map_err(|e| e.to_string())
        });
        disk::keep_newest(&self.dir, Self::FILES, Self::BYTES);
        written
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// An image run through the backbone, with the head-specific features computed on demand.
pub struct Encoded {
    backbone: Tensor,
    tracker: Option<tracker::Features>,
    detector: Option<detector::Features>,
}

/// A predicted mask: `MASK_SIDE²` logits over the model's square input (which the image was
/// stretched to), and a confidence 0..1.
#[derive(Clone, Debug)]
pub struct Prediction {
    pub logits: Vec<f32>,
    pub score: f32,
}

#[cfg(not(target_arch = "wasm32"))]
impl Sam3 {
    /// Load from a directory holding `model.safetensors` (the `facebook/sam3` checkpoint in
    /// Hugging Face format), `vocab.json` and `merges.txt`.
    pub fn load(dir: &Path) -> Result<Self> {
        Self::load_on(dir, best_device())
    }

    pub fn load_on(dir: &Path, device: Device) -> Result<Self> {
        let dtype = default_dtype(&device);
        Self::load_in(dir, device, dtype)
    }

    pub fn load_in(dir: &Path, device: Device, dtype: DType) -> Result<Self> {
        if !is_model_dir(dir) {
            return Err(Error::Missing(dir.to_path_buf()));
        }
        let weights = weights::Weights::open(&dir.join(WEIGHTS_FILE))?;
        let backbone = vit::Vit::new(Self::vb(&weights, &device, dtype).pp("detector_model.vision_encoder.backbone"))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            device,
            dtype,
            weights,
            backbone,
            tracker_neck: None,
            tracker: None,
            detector: None,
            tokenizer: None,
            texts: TextCache::persisted(),
        })
    }

    fn vb(w: &Arc<weights::Weights>, device: &Device, dtype: DType) -> VarBuilder<'static> {
        VarBuilder::from_backend(Box::new(weights::Backend(w.clone())), dtype, device.clone())
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    pub fn dtype(&self) -> DType {
        self.dtype
    }

    pub fn embedding_tag(&self) -> String {
        format!("{:016x}-p{PREPROCESS_VERSION}-{}", self.weights.fingerprint(), self.dtype.as_str())
    }

    pub fn encoded_from_backbone(&self, backbone: Tensor) -> Result<Encoded> {
        if backbone.dims() != [1, vit::HIDDEN, vit::GRID, vit::GRID] || backbone.dtype() != self.dtype {
            return Err(Error::Model(format!("stored embedding {:?} {:?} does not fit this model", backbone.dims(), backbone.dtype())));
        }
        Ok(Encoded { backbone: backbone.to_device(&self.device)?, tracker: None, detector: None })
    }

    pub fn encode_cancellable(&self, rgb: &[u8], w: usize, h: usize, cancel: &AtomicBool) -> Result<Encoded> {
        let pixels = mask::preprocess(rgb, w, h, INPUT)?;
        let pixels = Tensor::from_vec(pixels, (1, 3, INPUT, INPUT), &self.device)?.to_dtype(self.backbone.dtype())?;
        Ok(Encoded { backbone: self.backbone.forward_cancellable(&pixels, cancel)?, tracker: None, detector: None })
    }

    /// Run the backbone on an RGB image (8-bit, row-major, `w × h`), stretched to the square
    /// input like the reference preprocessing.
    pub fn encode(&self, rgb: &[u8], w: usize, h: usize) -> Result<Encoded> {
        let pixels = mask::preprocess(rgb, w, h, INPUT)?;
        let pixels = Tensor::from_vec(pixels, (1, 3, INPUT, INPUT), &self.device)?;
        self.encode_pixels(&pixels)
    }

    /// Run the backbone on preprocessed pixels `[1, 3, 1008, 1008]` (−1..1).
    pub fn encode_pixels(&self, pixels: &Tensor) -> Result<Encoded> {
        let dtype = self.backbone.dtype();
        let input = pixels.to_device(&self.device)?.to_dtype(dtype)?;
        Ok(Encoded { backbone: self.backbone.forward(&input)?, tracker: None, detector: None })
    }

    fn tracker_parts(&mut self) -> Result<(&neck::Neck, &tracker::Tracker)> {
        if self.tracker_neck.is_none() {
            self.tracker_neck = Some(neck::Neck::new(Self::vb(&self.weights, &self.device, self.dtype).pp("tracker_neck"))?);
        }
        if self.tracker.is_none() {
            self.tracker = Some(tracker::Tracker::new(Self::vb(&self.weights, &self.device, self.dtype).pp("tracker_model"))?);
        }
        match (&self.tracker_neck, &self.tracker) {
            (Some(n), Some(t)) => Ok((n, t)),
            _ => Err(Error::Model("tracker failed to load".into())),
        }
    }

    fn ready_tracker<'e>(&mut self, enc: &'e mut Encoded) -> Result<(&tracker::Tracker, &'e tracker::Features)> {
        let (neck, tracker) = self.tracker_parts()?;
        if enc.tracker.is_none() {
            let levels = neck.forward(&enc.backbone, 3)?;
            enc.tracker = Some(tracker.features(&levels)?);
        }
        let features = enc.tracker.as_ref().ok_or_else(|| Error::Model("tracker features".into()))?;
        Ok((tracker, features))
    }

    /// Compute the click decoder's features for `enc` now (so the first click is fast).
    pub fn prepare_clicks(&mut self, enc: &mut Encoded) -> Result<()> {
        self.ready_tracker(enc).map(|_| ())
    }

    /// Segment one object from clicks (positions normalized to the image, 0..1).
    pub fn segment_clicks(&mut self, enc: &mut Encoded, clicks: &[Click]) -> Result<Prediction> {
        self.segment_prompt(enc, clicks, None)
    }

    /// Segment one object from optional clicks and/or a normalized bounding box `[x0, y0, x1, y1]`.
    pub fn segment_prompt(&mut self, enc: &mut Encoded, clicks: &[Click], box_rect: Option<[f32; 4]>) -> Result<Prediction> {
        if clicks.is_empty() && box_rect.is_none() {
            return Err(Error::Model("no clicks or box".into()));
        }
        let (tracker, f) = self.ready_tracker(enc)?;
        let multimask = clicks.len() == 1 && box_rect.is_none();
        let p = tracker.predict(f, clicks, box_rect, multimask)?;
        Ok(Prediction { logits: p.logits, score: p.iou * sigmoid(p.object_score) })
    }

    pub fn hover_mask(&mut self, enc: &mut Encoded, x: f32, y: f32) -> Result<Vec<u8>> {
        let (tracker, f) = self.ready_tracker(enc)?;
        tracker.predict_quantized(f, Click { x, y, positive: true })
    }

    /// Segment one object from a single click, returning all 3 granularity candidates sorted from
    /// tightest (Part) to broadest (Broad) along with the index of the highest-IoU candidate.
    pub fn segment_clicks_multi(&mut self, enc: &mut Encoded, clicks: &[Click]) -> Result<MultiPrediction> {
        if clicks.is_empty() {
            return Err(Error::Model("no clicks".into()));
        }
        let (tracker, f) = self.ready_tracker(enc)?;
        tracker.predict_multi(f, clicks)
    }

    /// Detect all concept instances above `threshold` and optionally refine compact instance
    /// silhouettes through SAM 3's sharper `s0`/`s1` Tracker head (gated by IoU agreement).
    pub fn segment_text_instances(
        &mut self,
        enc: &mut Encoded,
        text: &str,
        threshold: f32,
        refine_with_tracker: bool,
    ) -> Result<Option<(Prediction, Vec<DetectedInstance>)>> {
        let mut insts = self.detect_instances(enc, text, threshold, 8)?;
        if insts.is_empty() {
            return Ok(None);
        }
        if refine_with_tracker {
            let (tracker, f) = self.ready_tracker(enc)?;
            for inst in &mut insts {
                let [x0, y0, x1, y1] = inst.box_norm;
                let bw = (x1 - x0).max(0.0);
                let bh = (y1 - y0).max(0.0);
                if bw < 0.03 || bh < 0.03 || bw * bh > 0.65 {
                    continue;
                }
                let seed = interior_peak(&inst.logits, MASK_SIDE);
                let clicks: Vec<Click> = seed.map(|(x, y)| Click { x, y, positive: true }).into_iter().collect();
                if let Ok(refined) = tracker.predict(f, &clicks, Some(inst.box_norm), false)
                    && logits_iou(&inst.logits, &refined.logits) >= 0.50
                {
                    inst.logits = refined.logits;
                }
            }
        }
        Ok(detector::merge_instances(&insts).map(|merged| (merged, insts)))
    }

    fn load_detector(&mut self) -> Result<()> {
        if self.detector.is_none() {
            self.detector = Some(detector::Detector::new(Self::vb(&self.weights, &self.device, self.dtype).pp("detector_model"))?);
        }
        if self.tokenizer.is_none() {
            self.tokenizer = Some(tokenizer::Tokenizer::load(&self.dir)?);
        }
        Ok(())
    }

    /// Segment every instance of the concept `text` names. Instances scoring above
    /// `threshold` (0..1, 0.5 is the reference default) are merged into one mask; `None` when
    /// nothing matches.
    pub fn segment_text(&mut self, enc: &mut Encoded, text: &str, threshold: f32) -> Result<Option<Prediction>> {
        Ok(detector::merge_instances(&self.detect_instances(enc, text, threshold, usize::MAX)?))
    }

    /// The best `max_instances` instances of `text` above `threshold`, best first.
    fn detect_instances(&mut self, enc: &mut Encoded, text: &str, threshold: f32, max_instances: usize) -> Result<Vec<DetectedInstance>> {
        let prompt = self.prompt(enc, text)?;
        let (Some(det), Some(f)) = (&self.detector, &enc.detector) else { return Err(Error::Model("detector features".into())) };
        det.predict_selected(f, &prompt, threshold, max_instances)
    }

    /// Load the detector, compute `enc`'s detector features, and encode `text` (cached by phrase).
    fn prompt(&mut self, enc: &mut Encoded, text: &str) -> Result<detector::CachedText> {
        self.load_detector()?;
        let (Some(det), Some(tok)) = (self.detector.as_mut(), &self.tokenizer) else { return Err(Error::Model("detector failed to load".into())) };
        if enc.detector.is_none() {
            enc.detector = Some(det.features(&enc.backbone)?);
        }
        if let Some(cached) = self.texts.get(text) {
            return Ok(cached);
        }
        let (ids, valid) = tok.encode(text);
        let tokens = StoredTexts::tokens(&ids, &valid);
        let tag = format!("{:016x}-{}", self.weights.fingerprint(), self.dtype.as_str());
        if let Some(stored) = self.texts.stored.as_ref().and_then(|s| s.load(&tag, &tokens, self.dtype, &self.device)) {
            self.texts.insert(text, stored.clone());
            return Ok(stored);
        }
        let encoded = det.text(&ids, &valid)?;
        if let Some(stored) = &self.texts.stored
            && let Err(why) = stored.store(&tag, &tokens, &encoded)
        {
            log::warn!("SAM 3 prompt cache write failed: {why}");
        }
        self.texts.insert(text, encoded.clone());
        Ok(encoded)
    }

    pub fn set_text_cache_dir(&mut self, dir: Option<PathBuf>) {
        self.texts = TextCache { stored: dir.map(|dir| StoredTexts { dir }), ..TextCache::default() };
    }

    pub fn text_encoder_loaded(&self) -> bool {
        self.detector.as_ref().is_some_and(detector::Detector::text_encoder_loaded)
    }

    /// Raw detector outputs for `text` (tests and tools).
    pub fn detect(&mut self, enc: &mut Encoded, text: &str) -> Result<detector::Output> {
        let prompt = self.prompt(enc, text)?;
        let (Some(det), Some(f)) = (&self.detector, &enc.detector) else { return Err(Error::Model("detector features".into())) };
        det.predict(f, &prompt)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Encoded {
    /// The backbone output `[1, 1024, 72, 72]` (tests).
    pub fn backbone(&self) -> &Tensor {
        &self.backbone
    }

    pub fn release_head_features(&mut self) {
        self.release_tracker_features();
        self.release_detector_features();
    }

    pub fn release_tracker_features(&mut self) {
        self.tracker = None;
    }

    pub fn release_detector_features(&mut self) {
        self.detector = None;
    }

    pub fn has_tracker_features(&self) -> bool {
        self.tracker.is_some()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

#[cfg(not(target_arch = "wasm32"))]
fn interior_peak(logits: &[f32], side: usize) -> Option<(f32, f32)> {
    if logits.len() < side * side {
        return None;
    }
    let mut best_val = 1.0f32;
    let mut best_pos = None;
    for y in (1..side.saturating_sub(1)).step_by(2) {
        for x in (1..side.saturating_sub(1)).step_by(2) {
            let v = logits[y * side + x];
            if v > best_val {
                best_val = v;
                best_pos = Some(((x as f32 + 0.5) / side as f32, (y as f32 + 0.5) / side as f32));
            }
        }
    }
    best_pos
}

#[cfg(not(target_arch = "wasm32"))]
fn logits_iou(a: &[f32], b: &[f32]) -> f32 {
    let (mut inter, mut union) = (0usize, 0usize);
    for (&va, &vb) in a.iter().zip(b) {
        let pa = va > 0.0;
        let pb = vb > 0.0;
        if pa && pb {
            inter += 1;
        }
        if pa || pb {
            union += 1;
        }
    }
    if union == 0 { 0.0 } else { inter as f32 / union as f32 }
}

#[cfg(not(target_arch = "wasm32"))]
pub use detector::Output as DetectorOutput;

#[cfg(not(target_arch = "wasm32"))]
/// Wait for queued GPU work to finish (benchmarks).
pub fn sync(model: &Sam3) -> Result<()> {
    Ok(model.device.synchronize()?)
}
