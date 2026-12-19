use std::path::Path;
use std::sync::Arc;

use filmlab_engine::core::{Decoded, DevelopSettings};
use filmlab_engine::darkroom::{SceneSemantics, SemanticKind};
use lightcraft_develop::SegMask;
use lightcraft_develop::segmask::MAX_DETAIL;
use lightcraft_segment::MASK_SIDE;

use crate::ml::face_parse::{self, FacePart, ParsedFace};
use crate::ml::frame::FrameKey;
use crate::ml::matting::{self, TrimapBand};
use crate::semantics::sam3::{self, JobOwner, MaskTarget, RgbSource, SegmentRequest};
use crate::semantics::vision::{self, VisionInstances};

pub const WHOLE: [f64; 4] = [0.0, 0.0, 1.0, 1.0];
const OUTSIDE: f32 = -12.0;
const LOGIT_CAP: f32 = 12.0;
const LOOSE_MARGIN_CELLS: f64 = 3.0;
const GATE_FLOOR: f32 = 0.10;
const GATE_SPAN: f32 = 0.35;
const RIVAL_ALPHA: f32 = 0.5;
const FACE_OWNER_ALPHA: f32 = 0.25;
const PERSON_AGREEMENT: f64 = 0.5;
const FACE_STRENGTH: f64 = 0.15;
const TINY_FACE_STRENGTH: f64 = 0.0;
const MATTE_STRENGTH: f64 = 0.25;
const SAM_STRENGTH: f64 = 0.5;
const SKIN_STRENGTH: f64 = 0.45;
const CLOTHES_STRENGTH: f64 = 0.4;
const VITMATTE_MISSING: &str =
    "vitmatte model isn't installed in ~/Library/Application Support/Filmlab/Models/matting; run scripts/install-matting.sh or use refine method guided";
const VITMATTE_FELL_BACK: &str = "vitmatte model not installed; fell back to guided refinement";
const SKIN_FEATURES: &[FacePart] = &[FacePart::Eyes, FacePart::Eyebrows, FacePart::Lips, FacePart::Teeth, FacePart::Hair, FacePart::Clothes];
const BODY_SKIN_EXCLUDE: &[FacePart] =
    &[FacePart::FaceSkin, FacePart::Eyes, FacePart::Eyebrows, FacePart::Lips, FacePart::Teeth, FacePart::Hair, FacePart::Clothes];
const COLLAR_EXCLUDE: &[FacePart] = &[FacePart::FaceSkin, FacePart::Neck, FacePart::Hair];
const HAIR_EXCLUDE: &[FacePart] = &[FacePart::FaceSkin, FacePart::Eyes, FacePart::Eyebrows, FacePart::Lips, FacePart::Teeth, FacePart::Ears];

type MatteOutcome = (Vec<SegMask>, &'static str, Option<String>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PortraitPart {
    Person,
    FaceSkin,
    BodySkin,
    Hair,
    Eyebrows,
    Eyes,
    Lips,
    Teeth,
    Neck,
    Ears,
    Clothes,
}

impl PortraitPart {
    pub const ALL: [Self; 11] = [
        Self::Person,
        Self::FaceSkin,
        Self::BodySkin,
        Self::Hair,
        Self::Eyebrows,
        Self::Eyes,
        Self::Lips,
        Self::Teeth,
        Self::Neck,
        Self::Ears,
        Self::Clothes,
    ];

    pub const UI_CHIPS: [Self; 9] = [
        Self::Person,
        Self::FaceSkin,
        Self::BodySkin,
        Self::Hair,
        Self::Eyes,
        Self::Eyebrows,
        Self::Lips,
        Self::Teeth,
        Self::Clothes,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::FaceSkin => "face_skin",
            Self::BodySkin => "body_skin",
            Self::Hair => "hair",
            Self::Eyebrows => "eyebrows",
            Self::Eyes => "eyes",
            Self::Lips => "lips",
            Self::Teeth => "teeth",
            Self::Neck => "neck",
            Self::Ears => "ears",
            Self::Clothes => "clothes",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Person => "Person",
            Self::FaceSkin => "Face Skin",
            Self::BodySkin => "Body Skin",
            Self::Hair => "Hair",
            Self::Eyebrows => "Eyebrows",
            Self::Eyes => "Eyes",
            Self::Lips => "Lips",
            Self::Teeth => "Teeth",
            Self::Neck => "Neck",
            Self::Ears => "Ears",
            Self::Clothes => "Clothes",
        }
    }

    pub fn from_key(raw: &str) -> Option<Self> {
        let norm: String = raw
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c == '-' || c == ' ' { '_' } else { c })
            .collect();
        match norm.as_str() {
            "person" | "people" => Some(Self::Person),
            "face_skin" | "faceskin" | "face" => Some(Self::FaceSkin),
            "body_skin" | "bodyskin" | "skin" => Some(Self::BodySkin),
            "hair" => Some(Self::Hair),
            "eyebrows" | "eyebrow" | "brows" | "brow" => Some(Self::Eyebrows),
            "eyes" | "eye" => Some(Self::Eyes),
            "lips" | "lip" => Some(Self::Lips),
            "teeth" | "tooth" | "mouth" => Some(Self::Teeth),
            "neck" => Some(Self::Neck),
            "ears" | "ear" => Some(Self::Ears),
            "clothes" | "clothing" | "cloth" | "outfit" => Some(Self::Clothes),
            _ => None,
        }
    }

    pub fn suggest(raw: &str) -> Option<&'static str> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        let squashed = lower.replace(['_', '-', ' '], "");
        Self::ALL
            .iter()
            .map(|p| p.key())
            .filter(|k| k.contains(&lower) || lower.contains(k) || k.replace('_', "") == squashed)
            .min_by_key(|k| k.len().abs_diff(lower.len()))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefineMethod {
    #[default]
    Auto,
    Off,
    Guided,
    VitMatte,
}

impl RefineMethod {
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "off" | "none" => Some(Self::Off),
            "guided" => Some(Self::Guided),
            "vitmatte" | "vit_matte" => Some(Self::VitMatte),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PortraitRequest {
    pub part: PortraitPart,
    pub person: Option<usize>,
    pub refine: RefineMethod,
}

#[derive(Clone, Debug)]
pub struct PortraitMaskOutput {
    pub seg: SegMask,
    pub details: Vec<SegMask>,
    pub name: String,
    pub refine_strength: f64,
    pub edge: f64,
    pub method: &'static str,
    pub fallback_reason: Option<String>,
}

pub fn matte_band_for_target(target_label: &str) -> Option<TrimapBand> {
    match target_label.trim().to_ascii_lowercase().as_str() {
        "hair" | "animal" | "dog" | "cat" | "bird" | "fur" | "foliage" | "trees" | "tree" | "leaves" | "grass" | "plants" => {
            Some(TrimapBand::Hair)
        }
        "person" | "people" | "subject" | "foreground" | "portrait" | "flowers" | "veil" | "glass" => Some(TrimapBand::Medium),
        _ => None,
    }
}

pub fn matte_band_for_prompt(text: &str) -> Option<TrimapBand> {
    matte_band_for_target(text).or_else(|| text.split(|c: char| !c.is_ascii_alphanumeric()).find_map(matte_band_for_target))
}

pub fn detected_people(path: &Path, rgba: &[u8], w: usize, h: usize) -> Option<Arc<VisionInstances>> {
    crate::semantics::vision::instances_for_file(path, rgba, w, h).ok()
}

pub fn people_revision(path: &Path, instances: &VisionInstances) -> String {
    let key = crate::cache::key(path).map(|k| k.raw()).unwrap_or(0);
    format!("{key:016x}:{}:{}:{}", instances.width, instances.height, instances.person_instances.len())
}

pub fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>().0.iter().flat_map(|px| [px[0], px[1], px[2]]).collect()
}

enum MatteDecision {
    Run(TrimapBand),
    Skip(&'static str, Option<String>),
}

fn matte_decision(target_label: &str, method: RefineMethod, installed: bool) -> Result<MatteDecision, String> {
    let band = matte_band_for_target(target_label);
    match method {
        RefineMethod::Off => Ok(MatteDecision::Skip("off", None)),
        RefineMethod::Guided => Ok(MatteDecision::Skip("guided", None)),
        RefineMethod::VitMatte if !installed => Err(VITMATTE_MISSING.into()),
        RefineMethod::VitMatte => Ok(MatteDecision::Run(band.unwrap_or(TrimapBand::Medium))),
        RefineMethod::Auto => Ok(match band {
            None => MatteDecision::Skip("guided", None),
            Some(_) if !installed => MatteDecision::Skip("guided", Some(VITMATTE_FELL_BACK.into())),
            Some(band) => MatteDecision::Run(band),
        }),
    }
}

pub fn vitmatte_tiles(rgb: &[u8], w: usize, h: usize, coarse_logits: &[f32], side: usize, band: TrimapBand) -> Result<Vec<SegMask>, String> {
    matting::refine_logits_with_vitmatte(rgb, w, h, coarse_logits, side, band).map(Option::unwrap_or_default)
}

fn refine_rgb_with_vitmatte(
    rgb: &[u8],
    w: usize,
    h: usize,
    coarse_logits: &[f32],
    side: usize,
    target_label: &str,
    method: RefineMethod,
) -> Result<MatteOutcome, String> {
    match matte_decision(target_label, method, matting::available())? {
        MatteDecision::Skip(method, reason) => Ok((Vec::new(), method, reason)),
        MatteDecision::Run(band) => {
            let tiles = vitmatte_tiles(rgb, w, h, coarse_logits, side, band)?;
            Ok(if tiles.is_empty() { (Vec::new(), "guided", None) } else { (tiles, "vitmatte", None) })
        }
    }
}

pub fn refine_with_vitmatte_for_target(
    rgba: &[u8],
    w: usize,
    h: usize,
    coarse_logits: &[f32],
    side: usize,
    target_label: &str,
    method: RefineMethod,
) -> Result<MatteOutcome, String> {
    if let MatteDecision::Skip(method, reason) = matte_decision(target_label, method, matting::available())? {
        return Ok((Vec::new(), method, reason));
    }
    refine_rgb_with_vitmatte(&rgba_to_rgb(rgba), w, h, coarse_logits, side, target_label, method)
}

#[derive(Clone, Copy)]
pub struct MaskPhotoContext<'a> {
    pub path: &'a Path,
    pub rgba: &'a [u8],
    pub w: usize,
    pub h: usize,
    pub decoded: Option<&'a Decoded>,
    pub settings: Option<&'a DevelopSettings>,
    pub look_hash: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paste {
    Replace,
    Max,
}

pub fn sample_logits(grid: &[f32], side: usize, rect: [f64; 4], u: f64, v: f64) -> f32 {
    let (rw, rh) = (rect[2] - rect[0], rect[3] - rect[1]);
    if side == 0 || grid.len() < side * side || rw <= 0.0 || rh <= 0.0 || u < rect[0] || u > rect[2] || v < rect[1] || v > rect[3] {
        return OUTSIDE;
    }
    let last = (side - 1) as f64;
    let fx = ((u - rect[0]) / rw * side as f64 - 0.5).clamp(0.0, last);
    let fy = ((v - rect[1]) / rh * side as f64 - 0.5).clamp(0.0, last);
    let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(side - 1), (y0 + 1).min(side - 1));
    let (tx, ty) = ((fx - x0 as f64) as f32, (fy - y0 as f64) as f32);
    let at = |x: usize, y: usize| grid[y * side + x];
    let top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * tx;
    let bottom = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * tx;
    top + (bottom - top) * ty
}

fn cell_center(rect: [f64; 4], side: usize, i: usize) -> (f64, f64) {
    let (x, y) = (i % side, i / side);
    let u = rect[0] + (x as f64 + 0.5) / side as f64 * (rect[2] - rect[0]);
    let v = rect[1] + (y as f64 + 0.5) / side as f64 * (rect[3] - rect[1]);
    (u, v)
}

pub fn resample_logits(src: &[f32], src_side: usize, src_rect: [f64; 4], side: usize, rect: [f64; 4]) -> Vec<f32> {
    (0..side * side)
        .map(|i| {
            let (u, v) = cell_center(rect, side, i);
            sample_logits(src, src_side, src_rect, u, v)
        })
        .collect()
}

pub fn paste_patch(grid: &mut [f32], side: usize, grid_rect: [f64; 4], patch: &[f32], patch_side: usize, patch_rect: [f64; 4], paste: Paste) {
    if patch_side == 0 || patch.len() < patch_side * patch_side {
        return;
    }
    for (i, cell) in grid.iter_mut().enumerate().take(side * side) {
        let (u, v) = cell_center(grid_rect, side, i);
        if u < patch_rect[0] || u > patch_rect[2] || v < patch_rect[1] || v > patch_rect[3] {
            continue;
        }
        let fine = sample_logits(patch, patch_side, patch_rect, u, v);
        *cell = match paste {
            Paste::Replace => fine,
            Paste::Max => cell.max(fine),
        };
    }
}

fn sample_plane_u8(alpha: &[u8], w: usize, h: usize, u: f64, v: f64) -> f32 {
    if w == 0 || h == 0 || alpha.len() < w * h {
        return 0.0;
    }
    let fx = (u * w as f64 - 0.5).clamp(0.0, (w - 1) as f64);
    let fy = (v * h as f64 - 0.5).clamp(0.0, (h - 1) as f64);
    let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = ((fx - x0 as f64) as f32, (fy - y0 as f64) as f32);
    let at = |x: usize, y: usize| f32::from(alpha[y * w + x]) / 255.0;
    let top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * tx;
    let bottom = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * tx;
    top + (bottom - top) * ty
}

fn sample_alpha(alpha: &[u8], w: usize, h: usize, side: usize, rect: [f64; 4]) -> Vec<f32> {
    (0..side * side)
        .map(|i| {
            let (u, v) = cell_center(rect, side, i);
            sample_plane_u8(alpha, w, h, u, v)
        })
        .collect()
}

fn dilate_alpha(values: &[f32], side: usize, radius: usize) -> Vec<f32> {
    if radius == 0 || side == 0 || values.len() < side * side {
        return values.to_vec();
    }
    let span = |i: usize| (i.saturating_sub(radius), (i + radius).min(side - 1));
    let mut rows = vec![0.0f32; side * side];
    for y in 0..side {
        for x in 0..side {
            let (lo, hi) = span(x);
            rows[y * side + x] = values[y * side + lo..=y * side + hi].iter().copied().fold(0.0, f32::max);
        }
    }
    let mut out = vec![0.0f32; side * side];
    for y in 0..side {
        let (lo, hi) = span(y);
        for x in 0..side {
            out[y * side + x] = (lo..=hi).map(|yy| rows[yy * side + x]).fold(0.0, f32::max);
        }
    }
    out
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn alpha_logits(alpha: &[f32]) -> Vec<f32> {
    alpha.iter().map(|&a| ((a - 0.5) * 2.0 * LOGIT_CAP).clamp(-LOGIT_CAP, LOGIT_CAP)).collect()
}

pub fn empty_grid() -> Vec<f32> {
    vec![OUTSIDE; MASK_SIDE * MASK_SIDE]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateMargin {
    Strict,
    Loose,
}

impl GateMargin {
    fn radius_on(self, side: usize) -> usize {
        match self {
            GateMargin::Strict => 0,
            GateMargin::Loose => ((LOOSE_MARGIN_CELLS * side as f64 / MASK_SIDE as f64).round() as usize).max(1),
        }
    }
}

pub struct PersonGate<'a> {
    pub people: &'a VisionInstances,
    pub index: usize,
    pub margin: GateMargin,
}

impl PersonGate<'_> {
    pub fn weights(&self, side: usize, rect: [f64; 4]) -> Vec<f32> {
        let (w, h) = (self.people.width, self.people.height);
        let Some(person) = self.people.person_instances.get(self.index) else {
            return vec![0.0; side * side];
        };
        let own = sample_alpha(&person.alpha, w, h, side, rect);
        let reach = dilate_alpha(&own, side, self.margin.radius_on(side));
        let mut rival = vec![0.0f32; side * side];
        for (i, other) in self.people.person_instances.iter().enumerate() {
            if i == self.index {
                continue;
            }
            for (r, a) in rival.iter_mut().zip(sample_alpha(&other.alpha, w, h, side, rect)) {
                *r = r.max(a);
            }
        }
        own.iter()
            .zip(&reach)
            .zip(&rival)
            .map(|((&o, &d), &r)| if r > RIVAL_ALPHA && r > o { 0.0 } else { smoothstep((d - GATE_FLOOR) / GATE_SPAN) })
            .collect()
    }

    pub fn apply(&self, logits: &mut [f32], side: usize, rect: [f64; 4]) {
        for (l, g) in logits.iter_mut().zip(self.weights(side, rect)) {
            *l = *l * g + OUTSIDE * (1.0 - g);
        }
    }
}

fn gate_segmask(mask: SegMask, gate: Option<&PersonGate<'_>>) -> SegMask {
    let (Some(gate), Some(mut logits), Some(rect)) = (gate, mask.logits(), mask.bounds()) else {
        return mask;
    };
    let side = mask.side as usize;
    gate.apply(&mut logits, side, rect);
    SegMask::from_logits_in(side, &logits, rect)
}

#[derive(Clone, Copy, Debug)]
pub struct FaceRefine {
    pub include: &'static [FacePart],
    pub exclude: &'static [FacePart],
    pub keep_coarse: bool,
}

impl FaceRefine {
    const fn only(parts: &'static [FacePart]) -> Self {
        FaceRefine { include: parts, exclude: &[], keep_coarse: false }
    }

    const fn around(include: &'static [FacePart], exclude: &'static [FacePart]) -> Self {
        FaceRefine { include, exclude, keep_coarse: true }
    }
}

pub fn face_refine_for_key(key: &str) -> Option<FaceRefine> {
    match key.trim().to_ascii_lowercase().replace([' ', '-'], "_").as_str() {
        "skin" => Some(FaceRefine::around(&[], SKIN_FEATURES)),
        "face_skin" | "face" => Some(FaceRefine::around(&[FacePart::FaceSkin, FacePart::Neck], SKIN_FEATURES)),
        "eyes" | "eye" => Some(FaceRefine::only(&[FacePart::Eyes])),
        "lips" | "lip" | "mouth" => Some(FaceRefine::only(&[FacePart::Lips])),
        "eyebrows" | "eyebrow" | "brows" => Some(FaceRefine::only(&[FacePart::Eyebrows])),
        "teeth" => Some(FaceRefine::only(&[FacePart::Teeth])),
        "neck" => Some(FaceRefine::only(&[FacePart::Neck])),
        _ => None,
    }
}

pub fn face_parts_for_key(key: &str) -> Option<FaceRefine> {
    face_refine_for_key(key).filter(|spec| !spec.include.is_empty()).map(|spec| FaceRefine { keep_coarse: false, ..spec })
}

pub struct ParsedCrop {
    parsed: Arc<ParsedFace>,
    rgb: Vec<u8>,
}

pub fn parse_faces(key: FrameKey, rgb: &[u8], w: usize, h: usize, boxes: &[[f32; 4]]) -> Result<Vec<ParsedCrop>, String> {
    if boxes.is_empty() || !face_parse::available() {
        return Ok(Vec::new());
    }
    let mut ordered = boxes.to_vec();
    ordered.sort_by(|a, b| (b[2] * b[3]).total_cmp(&(a[2] * a[3])));
    let mut out = Vec::new();
    for face_box in ordered.into_iter().take(MAX_DETAIL) {
        if let Some(parsed) = face_parse::parse_face_cached(key, rgb, w, h, face_box)? {
            let crop = face_parse::crop_rgb(rgb, w, h, &parsed);
            out.push(ParsedCrop { parsed, rgb: crop });
        }
    }
    Ok(out)
}

fn carve_face_exclusions(tiles: &mut [SegMask], faces: &[ParsedCrop], exclude: &[FacePart]) {
    if tiles.is_empty() || faces.is_empty() || exclude.is_empty() {
        return;
    }
    let exclusions: Vec<(usize, [f64; 4], Vec<f32>)> = faces
        .iter()
        .filter_map(|face| Some((face.parsed.side, face.parsed.crop_rect, part_logits(face, exclude)?)))
        .collect();
    for tile in tiles.iter_mut() {
        let Some(mut logits) = tile.logits() else { continue };
        let side = tile.side as usize;
        let rect = tile.rect.unwrap_or(WHOLE);
        let mut changed = false;
        for (ex_side, ex_rect, ex_grid) in &exclusions {
            if rect[2] <= ex_rect[0] || rect[0] >= ex_rect[2] || rect[3] <= ex_rect[1] || rect[1] >= ex_rect[3] {
                continue;
            }
            for (i, v) in logits.iter_mut().enumerate() {
                let (u, w) = cell_center(rect, side, i);
                if u >= ex_rect[0] && u <= ex_rect[2] && w >= ex_rect[1] && w <= ex_rect[3] {
                    let ex = sample_logits(ex_grid, *ex_side, *ex_rect, u, w);
                    if ex > 0.0 {
                        *v = (*v).min(-ex);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            *tile = SegMask::from_logits_in(side, &logits, rect);
        }
    }
}

fn part_logits(face: &ParsedCrop, parts: &[FacePart]) -> Option<Vec<f32>> {
    (!parts.is_empty()).then(|| face_parse::parts_logits(&face.parsed, parts, Some(&face.rgb)))
}

pub fn refine_with_faces(coarse: &mut [f32], faces: &[ParsedCrop], spec: FaceRefine, gate: Option<&PersonGate<'_>>) -> Vec<SegMask> {
    let paste = if spec.keep_coarse { Paste::Replace } else { Paste::Max };
    let mut details = Vec::with_capacity(faces.len());
    for face in faces {
        let (side, rect) = (face.parsed.side, face.parsed.crop_rect);
        let mut patch = if spec.keep_coarse { resample_logits(coarse, MASK_SIDE, WHOLE, side, rect) } else { vec![OUTSIDE; side * side] };
        if let Some(include) = part_logits(face, spec.include) {
            for (p, i) in patch.iter_mut().zip(include) {
                *p = p.max(i);
            }
        }
        if let Some(exclude) = part_logits(face, spec.exclude) {
            for (p, e) in patch.iter_mut().zip(exclude) {
                if e > -0.75 {
                    *p = p.min(-(e + 1.5));
                }
            }
        }
        if let Some(gate) = gate {
            gate.apply(&mut patch, side, rect);
        }
        paste_patch(coarse, MASK_SIDE, WHOLE, &patch, side, rect, paste);
        details.push(SegMask::from_logits_in(side, &patch, rect));
    }
    details
}

fn check_person(person: Option<usize>, count: usize) -> Result<(), String> {
    match person {
        Some(_) if count == 0 => Err("no people detected in this photo".into()),
        Some(i) if i >= count => Err(format!("no person {} detected ({count} found: 1..={count}); inspect people first", i + 1)),
        _ => Ok(()),
    }
}

fn portrait_name(part: PortraitPart, person: Option<usize>, count: usize) -> String {
    match (part, person) {
        (PortraitPart::Person, Some(i)) => format!("Person {}", i + 1),
        (_, Some(i)) if count > 1 => format!("Person {} {}", i + 1, part.label()),
        _ => part.label().to_string(),
    }
}

fn nothing_found(what: &str) -> String {
    if sam3::available() || face_parse::available() {
        format!("no {what} found")
    } else {
        format!("can't find {what}: neither SAM 3 nor the face parsing model is installed")
    }
}

fn agreement(a: &[f32], b: &[f32]) -> f64 {
    let (mut both, mut either) = (0usize, 0usize);
    for (&x, &y) in a.iter().zip(b) {
        both += usize::from(x > 0.0 && y > 0.0);
        either += usize::from(x > 0.0 || y > 0.0);
    }
    if either == 0 { 0.0 } else { both as f64 / either as f64 }
}

struct PortraitScene {
    people: Arc<VisionInstances>,
    semantics: SceneSemantics,
}

impl PortraitScene {
    fn load(ctx: &MaskPhotoContext<'_>) -> Result<Self, String> {
        let cached = crate::cache::key(ctx.path).and_then(|k| crate::cache::semantics(&k));
        if let Some(semantics) = cached.clone()
            && let Some(people) = detected_people(ctx.path, ctx.rgba, ctx.w, ctx.h)
        {
            return Ok(PortraitScene { people, semantics });
        }
        let (fresh, people) = vision::AppleVisionProvider.analyse_with_instances(ctx.rgba, ctx.w, ctx.h)?;
        Ok(PortraitScene { people: vision::remember_instances(ctx.path, people), semantics: cached.unwrap_or(fresh) })
    }

    fn person_count(&self) -> usize {
        self.people.person_instances.len()
    }

    fn owner_of(&self, face_box: [f32; 4]) -> Option<usize> {
        let p = &self.people;
        let u = f64::from(face_box[0] + 0.5 * face_box[2]);
        let v = f64::from(face_box[1] + 0.5 * face_box[3]);
        p.person_instances
            .iter()
            .enumerate()
            .map(|(i, person)| (i, sample_plane_u8(&person.alpha, p.width, p.height, u, v)))
            .filter(|&(_, a)| a >= FACE_OWNER_ALPHA)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    fn face_boxes(&self, person: Option<usize>) -> Vec<[f32; 4]> {
        self.semantics.faces.iter().map(|f| f.box_norm).filter(|b| person.is_none_or(|i| self.owner_of(*b) == Some(i))).collect()
    }

    fn plane_logits(&self, kind: SemanticKind) -> Option<Vec<f32>> {
        let plane = self.semantics.plane(kind)?;
        Some(alpha_logits(&sample_alpha(&plane.alpha, self.semantics.width, self.semantics.height, MASK_SIDE, WHOLE)))
    }
}

struct Built {
    coarse: Vec<f32>,
    details: Vec<SegMask>,
    method: &'static str,
    refine_strength: f64,
    fallback_reason: Option<String>,
}

impl Built {
    fn covers_anything(&self) -> bool {
        self.coarse.iter().any(|&l| l > 0.0) || self.details.iter().any(|d| d.logits().is_some_and(|l| l.iter().any(|&v| v > 0.0)))
    }
}

struct Job<'a> {
    ctx: &'a MaskPhotoContext<'a>,
    scene: &'a PortraitScene,
    req: &'a PortraitRequest,
    owner: JobOwner,
    rgb: Vec<u8>,
}

impl Job<'_> {
    fn gate(&self, margin: GateMargin) -> Option<PersonGate<'_>> {
        self.req.person.map(|index| PersonGate { people: &self.scene.people, index, margin })
    }

    fn gated(&self, mut logits: Vec<f32>, margin: GateMargin) -> Vec<f32> {
        if let Some(gate) = self.gate(margin) {
            gate.apply(&mut logits, MASK_SIDE, WHOLE);
        }
        logits
    }

    fn faces(&self) -> Result<Vec<ParsedCrop>, String> {
        let key = FrameKey::of_view(self.ctx.path, self.ctx.look_hash, self.ctx.w, self.ctx.h);
        parse_faces(key, &self.rgb, self.ctx.w, self.ctx.h, &self.scene.face_boxes(self.req.person))
    }

    fn sam(&self, target: MaskTarget) -> Result<Option<Vec<f32>>, String> {
        if !sam3::available() {
            return Ok(None);
        }
        let ctx = self.ctx;
        let fallback = DevelopSettings::default();
        let photo_key = sam3::encoded_key(ctx.path, ctx.look_hash);
        let source = match (ctx.decoded, ctx.settings) {
            (Some(_), Some(_)) => RgbSource::Render,
            _ => RgbSource::Frame { rgba: ctx.rgba, w: ctx.w, h: ctx.h },
        };
        let req = SegmentRequest {
            photo_key: &photo_key,
            path: ctx.path,
            facts: "",
            settings: ctx.settings.unwrap_or(&fallback),
            look_hash: ctx.look_hash,
            decoded: ctx.decoded.cloned(),
            semantics: Some(&self.scene.semantics),
            owner: self.owner,
            cancel: None,
        };
        Ok(sam3::segment_target_coarse(&req, target, &source)?.map(|found| found.logits))
    }

    fn matte(&self, coarse: Vec<f32>, fallback: Vec<SegMask>, label: &str, base: (&'static str, f64), margin: GateMargin) -> Result<Built, String> {
        let (tiles, method, fallback_reason) =
            refine_rgb_with_vitmatte(&self.rgb, self.ctx.w, self.ctx.h, &coarse, MASK_SIDE, label, self.req.refine)?;
        if tiles.is_empty() {
            return Ok(Built { coarse, details: fallback, method: base.0, refine_strength: base.1, fallback_reason });
        }
        let gate = self.gate(margin);
        let details = tiles.into_iter().map(|tile| gate_segmask(tile, gate.as_ref())).collect();
        Ok(Built { coarse, details, method, refine_strength: MATTE_STRENGTH, fallback_reason })
    }

    fn face_part(&self, parts: &'static [FacePart], margin: GateMargin, target: MaskTarget) -> Result<Built, String> {
        let faces = self.faces()?;
        if faces.is_empty() {
            let why = if face_parse::available() { "no face found" } else { "the face parsing model isn't installed" };
            return self.sam_only(target, margin, why);
        }
        let gate = self.gate(margin);
        let mut coarse = empty_grid();
        let details = refine_with_faces(&mut coarse, &faces, FaceRefine::only(parts), gate.as_ref());
        let refine_strength = if parts.iter().all(|p| matches!(p, FacePart::FaceSkin | FacePart::Neck)) {
            FACE_STRENGTH
        } else {
            TINY_FACE_STRENGTH
        };
        Ok(Built { coarse, details, method: "face_parse", refine_strength, fallback_reason: None })
    }

    fn sam_only(&self, target: MaskTarget, margin: GateMargin, why: &str) -> Result<Built, String> {
        if !sam3::available() {
            return Err(format!("{why} and SAM 3 isn't available: {}", sam3::missing_model_message()));
        }
        let Some(logits) = self.sam(target)? else {
            return Err(format!("no {} found", target.label.to_lowercase()));
        };
        Ok(Built {
            coarse: self.gated(logits, margin),
            details: Vec::new(),
            method: "sam3",
            refine_strength: SAM_STRENGTH,
            fallback_reason: Some(format!("{why}; used SAM 3")),
        })
    }

    fn hair(&self) -> Result<Built, String> {
        let sam = self.sam(sam3::TARGET_HAIR)?;
        let faces = self.faces()?;
        if sam.is_none() && faces.is_empty() {
            return Err(nothing_found("hair"));
        }
        let base = if faces.is_empty() { "sam3" } else { "face_parse" };
        let gate = self.gate(GateMargin::Loose);
        let mut coarse = self.gated(sam.unwrap_or_else(empty_grid), GateMargin::Loose);
        let details = refine_with_faces(&mut coarse, &faces, FaceRefine::around(&[FacePart::Hair], HAIR_EXCLUDE), gate.as_ref());
        let mut built = self.matte(coarse, details, "hair", (base, SAM_STRENGTH), GateMargin::Loose)?;
        if built.method == "vitmatte" {
            carve_face_exclusions(&mut built.details, &faces, HAIR_EXCLUDE);
        }
        Ok(built)
    }

    fn person(&self) -> Result<Built, String> {
        let people = &self.scene.people;
        let target = if people.person_instances.len() > 1 { sam3::TARGET_PEOPLE } else { sam3::TARGET_PERSON };
        let sam = self.sam(target)?;
        let (coarse, base) = match self.req.person {
            Some(index) => {
                let person = people.person_instances.get(index).ok_or_else(|| format!("no person {} detected", index + 1))?;
                let silhouette = alpha_logits(&sample_alpha(&person.alpha, people.width, people.height, MASK_SIDE, WHOLE));
                match sam.map(|l| self.gated(l, GateMargin::Loose)) {
                    Some(tight) if agreement(&tight, &silhouette) >= PERSON_AGREEMENT => (tight, "sam3"),
                    _ => (silhouette, "vision"),
                }
            }
            None => match sam {
                Some(l) => (l, "sam3"),
                None if !people.person_instances.is_empty() => {
                    let mut union = vec![0.0f32; MASK_SIDE * MASK_SIDE];
                    for person in &people.person_instances {
                        for (u, a) in union.iter_mut().zip(sample_alpha(&person.alpha, people.width, people.height, MASK_SIDE, WHOLE)) {
                            *u = u.max(a);
                        }
                    }
                    (alpha_logits(&union), "vision")
                }
                None => return Err("no people detected in this photo".into()),
            },
        };
        self.matte(coarse, Vec::new(), "person", (base, SAM_STRENGTH), GateMargin::Loose)
    }

    fn body_skin(&self) -> Result<Built, String> {
        let (coarse, base, fallback_reason) = match self.sam(sam3::TARGET_SKIN)? {
            Some(l) => (l, "sam3", None),
            None => match self.scene.plane_logits(SemanticKind::Skin) {
                Some(l) if !sam3::available() => (l, "vision", Some("SAM 3 isn't installed; used Vision's skin estimate".to_string())),
                _ => return Err(nothing_found("body skin")),
            },
        };
        let gate = self.gate(GateMargin::Strict);
        let mut coarse = self.gated(coarse, GateMargin::Strict);
        let faces = self.faces()?;
        let details = refine_with_faces(&mut coarse, &faces, FaceRefine::around(&[], BODY_SKIN_EXCLUDE), gate.as_ref());
        let method = if faces.is_empty() { base } else { "face_parse" };
        Ok(Built { coarse, details, method, refine_strength: SKIN_STRENGTH, fallback_reason })
    }

    fn clothes(&self) -> Result<Built, String> {
        let sam = self.sam(sam3::TARGET_CLOTHES)?;
        let faces = self.faces()?;
        if sam.is_none() && faces.is_empty() {
            return Err(nothing_found("clothes"));
        }
        let method = if faces.is_empty() { "sam3" } else { "face_parse" };
        let gate = self.gate(GateMargin::Loose);
        let mut coarse = self.gated(sam.unwrap_or_else(empty_grid), GateMargin::Loose);
        let details = refine_with_faces(&mut coarse, &faces, FaceRefine::around(&[FacePart::Clothes], COLLAR_EXCLUDE), gate.as_ref());
        Ok(Built { coarse, details, method, refine_strength: CLOTHES_STRENGTH, fallback_reason: None })
    }
}

fn face_target(key: &'static str, label: &'static str, prompt: &'static str, base: MaskTarget) -> MaskTarget {
    MaskTarget { key, label, prompt, fallback_prompt: None, exclude_prompt: None, ..base }
}

pub fn build_portrait_mask(ctx: &MaskPhotoContext<'_>, req: &PortraitRequest, owner: JobOwner) -> Result<PortraitMaskOutput, String> {
    if ctx.w == 0 || ctx.h == 0 || ctx.rgba.len() != ctx.w * ctx.h * 4 {
        return Err(format!("portrait masks need {}x{} RGBA, got {} bytes", ctx.w, ctx.h, ctx.rgba.len()));
    }
    let scene = PortraitScene::load(ctx)?;
    let count = scene.person_count();
    check_person(req.person, count)?;
    let job = Job { ctx, scene: &scene, req, owner, rgb: rgba_to_rgb(ctx.rgba) };
    let built = match req.part {
        PortraitPart::Person => job.person()?,
        PortraitPart::Hair => job.hair()?,
        PortraitPart::BodySkin => job.body_skin()?,
        PortraitPart::Clothes => job.clothes()?,
        PortraitPart::FaceSkin => job.face_part(&[FacePart::FaceSkin], GateMargin::Strict, sam3::TARGET_FACE_SKIN)?,
        PortraitPart::Eyes => job.face_part(&[FacePart::Eyes], GateMargin::Strict, sam3::TARGET_EYES)?,
        PortraitPart::Lips => job.face_part(&[FacePart::Lips], GateMargin::Strict, sam3::TARGET_LIPS)?,
        PortraitPart::Eyebrows => job.face_part(&[FacePart::Eyebrows], GateMargin::Strict, face_target("eyebrows", "Eyebrows", "eyebrow", sam3::TARGET_EYES))?,
        PortraitPart::Teeth => job.face_part(&[FacePart::Teeth], GateMargin::Strict, face_target("teeth", "Teeth", "teeth", sam3::TARGET_LIPS))?,
        PortraitPart::Neck => job.face_part(
            &[FacePart::Neck],
            GateMargin::Strict,
            MaskTarget { gate_by_face: false, ..face_target("neck", "Neck", "neck", sam3::TARGET_EYES) },
        )?,
        PortraitPart::Ears => job.face_part(&[FacePart::Ears], GateMargin::Loose, face_target("ears", "Ears", "ear", sam3::TARGET_EYES))?,
    };
    if !built.covers_anything() {
        let on = req.person.map(|i| format!(" on person {}", i + 1)).unwrap_or_default();
        return Err(format!("no {} found{on}", req.part.label().to_lowercase()));
    }
    Ok(PortraitMaskOutput {
        seg: SegMask::from_logits(MASK_SIDE, &built.coarse),
        details: built.details.into_iter().take(MAX_DETAIL).collect(),
        name: portrait_name(req.part, req.person, count),
        refine_strength: built.refine_strength,
        edge: 0.0,
        method: built.method,
        fallback_reason: built.fallback_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantics::vision::PersonInstance;

    fn band_people(width: usize, bands: &[(usize, usize)]) -> VisionInstances {
        let height = 4;
        let person_instances = bands
            .iter()
            .enumerate()
            .map(|(index, &(x0, x1))| {
                let mut alpha = vec![0u8; width * height];
                for row in alpha.chunks_exact_mut(width) {
                    row[x0..x1].fill(255);
                }
                PersonInstance { index, box_norm: [x0 as f32 / width as f32, 0.0, (x1 - x0) as f32 / width as f32, 1.0], alpha, face_indices: Vec::new() }
            })
            .collect();
        VisionInstances { width, height, person_instances, ..VisionInstances::default() }
    }

    #[test]
    fn portrait_parts_parse_their_keys_and_suggest_near_misses() {
        assert_eq!(PortraitPart::from_key("Face-Skin"), Some(PortraitPart::FaceSkin));
        assert_eq!(PortraitPart::from_key(" brows "), Some(PortraitPart::Eyebrows));
        assert_eq!(PortraitPart::from_key("outfit"), Some(PortraitPart::Clothes));
        assert_eq!(PortraitPart::from_key("nose"), None);
        assert_eq!(PortraitPart::suggest("eye"), Some("eyes"));
        assert_eq!(PortraitPart::suggest("bodyskin"), Some("body_skin"));
        for part in PortraitPart::ALL {
            assert_eq!(PortraitPart::from_key(part.key()), Some(part));
        }
    }

    #[test]
    fn organic_targets_get_a_matting_band_and_hard_edged_ones_do_not() {
        assert_eq!(matte_band_for_target("Hair"), Some(TrimapBand::Hair));
        assert_eq!(matte_band_for_target("people"), Some(TrimapBand::Medium));
        assert_eq!(matte_band_for_target("sky"), None);
        assert_eq!(matte_band_for_prompt("human hair"), Some(TrimapBand::Hair));
        assert_eq!(matte_band_for_prompt("clothing, shirt, jacket"), None);
    }

    #[test]
    fn refine_methods_choose_vitmatte_only_when_asked_and_installed() {
        let err = matte_decision("sky", RefineMethod::VitMatte, false).err().unwrap_or_default();
        assert!(err.contains("vitmatte model isn't installed"), "{err}");
        assert!(matches!(matte_decision("sky", RefineMethod::VitMatte, true), Ok(MatteDecision::Run(TrimapBand::Medium))));
        assert!(matches!(matte_decision("hair", RefineMethod::Auto, true), Ok(MatteDecision::Run(TrimapBand::Hair))));
        assert!(matches!(matte_decision("hair", RefineMethod::Auto, false), Ok(MatteDecision::Skip("guided", Some(_)))));
        assert!(matches!(matte_decision("sky", RefineMethod::Auto, true), Ok(MatteDecision::Skip("guided", None))));
        assert!(matches!(matte_decision("hair", RefineMethod::Off, true), Ok(MatteDecision::Skip("off", None))));
        let rgba = vec![0u8; 4 * 4 * 4];
        let off = refine_with_vitmatte_for_target(&rgba, 4, 4, &[0.0; 16], 4, "hair", RefineMethod::Guided);
        assert_eq!(off, Ok((Vec::new(), "guided", None)));
    }

    #[test]
    fn a_person_gate_keeps_its_person_and_never_bleeds_into_a_neighbour() {
        let people = band_people(MASK_SIDE, &[(0, 100), (102, 200)]);
        let row = |margin: GateMargin, index: usize| {
            let w = PersonGate { people: &people, index, margin }.weights(MASK_SIDE, WHOLE);
            w[MASK_SIDE * 2..MASK_SIDE * 3].to_vec()
        };
        let strict = row(GateMargin::Strict, 0);
        let loose = row(GateMargin::Loose, 0);
        assert!(strict[50] > 0.99 && loose[50] > 0.99);
        assert!(strict[101] < 0.01, "strict gates stop at the silhouette");
        assert!(loose[101] > 0.99, "loose gates reach past the silhouette for flyaway hair");
        assert!(loose[102] < 0.01 && loose[150] < 0.01, "a neighbour's pixels never pass");
        assert!(loose[250] < 0.01);
        let second = row(GateMargin::Loose, 1);
        assert!(second[150] > 0.99 && second[99] < 0.01);
    }

    #[test]
    fn people_are_named_and_checked_by_their_one_based_number() {
        assert_eq!(portrait_name(PortraitPart::FaceSkin, None, 2), "Face Skin");
        assert_eq!(portrait_name(PortraitPart::FaceSkin, Some(1), 2), "Person 2 Face Skin");
        assert_eq!(portrait_name(PortraitPart::Hair, Some(0), 1), "Hair");
        assert_eq!(portrait_name(PortraitPart::Person, Some(0), 1), "Person 1");
        assert_eq!(check_person(Some(2), 2), Err("no person 3 detected (2 found: 1..=2); inspect people first".into()));
        assert_eq!(check_person(Some(0), 0), Err("no people detected in this photo".into()));
        assert_eq!(check_person(Some(1), 2), Ok(()));
    }

    #[test]
    fn face_parsing_carves_features_out_of_skin_inside_the_face_crop() {
        let side = 32;
        let eye = FacePart::Eyes.classes()[0];
        let skin = FacePart::FaceSkin.classes()[0];
        let mut classes = vec![skin; side * side];
        for row in classes.chunks_exact_mut(side).skip(10).take(6) {
            row[8..14].fill(eye);
        }
        let rect = [0.25, 0.25, 0.75, 0.75];
        let face = ParsedCrop { parsed: Arc::new(ParsedFace { crop_rect: rect, classes, side }), rgb: vec![128; side * side * 3] };
        let mut coarse = vec![6.0f32; MASK_SIDE * MASK_SIDE];
        let details = refine_with_faces(&mut coarse, std::slice::from_ref(&face), FaceRefine::around(&[], SKIN_FEATURES), None);
        assert_eq!(details.len(), 1);
        let eye_u = rect[0] + 11.0 / side as f64 * 0.5;
        let eye_v = rect[1] + 13.0 / side as f64 * 0.5;
        assert!(sample_logits(&coarse, MASK_SIDE, WHOLE, eye_u, eye_v) < 0.0, "the eye leaves the skin mask");
        assert!(sample_logits(&coarse, MASK_SIDE, WHOLE, 0.6, 0.6) > 0.0, "skin around it stays");
        assert!(sample_logits(&coarse, MASK_SIDE, WHOLE, 0.1, 0.1) > 5.0, "outside the crop is untouched");
        let patch = details[0].logits().unwrap_or_default();
        assert!(sample_logits(&patch, side, rect, eye_u, eye_v) < 0.0);
    }

    #[test]
    fn patches_paste_back_where_they_came_from() {
        let grid: Vec<f32> = (0..MASK_SIDE * MASK_SIDE).map(|i| (i % MASK_SIDE) as f32 / MASK_SIDE as f32 * 8.0 - 4.0).collect();
        let rect = [0.2, 0.3, 0.6, 0.7];
        let patch = resample_logits(&grid, MASK_SIDE, WHOLE, 128, rect);
        let mut back = vec![OUTSIDE; MASK_SIDE * MASK_SIDE];
        paste_patch(&mut back, MASK_SIDE, WHOLE, &patch, 128, rect, Paste::Replace);
        let (u, v) = (0.4, 0.5);
        assert!((sample_logits(&back, MASK_SIDE, WHOLE, u, v) - sample_logits(&grid, MASK_SIDE, WHOLE, u, v)).abs() < 0.05);
        assert_eq!(sample_logits(&back, MASK_SIDE, WHOLE, 0.9, 0.9), OUTSIDE);
    }
}
