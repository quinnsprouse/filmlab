//! Mask evaluation: each mask becomes an alpha plane at output resolution.
//!
//! Shapes are defined in normalized oriented-image coordinates; sizes are in "long-edge units".
//! Components combine with Add (max), Subtract (a·(1−c)) and Intersect (a·c).
//!
//! AI shapes (Sky, Subject, Background, People) use the segmentation [`Mattes`] the source carries
//! (DNG semantic masks, e.g. iPhone ProRAW's) when it has a matching one, else a heuristic.

use std::hash::Hash;
use std::sync::Arc;

use lightcraft_develop::{BrushStroke, LocalAdjustments, Mask, MaskOp, MaskShape, SegMask};
use lightcraft_geom::{Orientation, Point};
use rayon::prelude::*;
use lightcraft_raster::{Image, Plane, Rgb32f};

use crate::for_rows;
use crate::geometry::Frame;

/// What an embedded segmentation matte selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatteKind {
    Sky,
    /// A whole person (all people in the photo).
    Person,
    Skin,
    Hair,
    Teeth,
    Glasses,
}

#[derive(Clone, Default, PartialEq)]
pub struct Mattes {
    mattes: Vec<(MatteKind, Image<u8>)>,
    depth: Option<Arc<Image<f32>>>,
    revision: u64,
}

fn next_matte_revision() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl std::fmt::Debug for Mattes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.mattes.iter().map(|(k, m)| (k, m.width, m.height)))
            .entries(self.depth.iter().map(|d| ("depth", d.width, d.height)))
            .finish()
    }
}

impl Mattes {
    pub fn push(&mut self, kind: MatteKind, matte: Image<u8>) {
        if matte.width > 0 && matte.height > 0 && matte.data.len() == matte.width * matte.height {
            self.mattes.push((kind, matte));
            self.revision = next_matte_revision();
        }
    }

    pub fn with_depth(mut self, depth: Arc<Image<f32>>) -> Self {
        if depth.width > 0 && depth.height > 0 && depth.data.len() == depth.width * depth.height {
            self.depth = Some(depth);
            self.revision = next_matte_revision();
        }
        self
    }

    pub fn depth(&self) -> Option<&Image<f32>> {
        self.depth.as_deref()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_empty(&self) -> bool {
        self.mattes.is_empty() && self.depth.is_none()
    }

    /// Memory held (bytes).
    pub fn bytes(&self) -> usize {
        self.mattes.iter().map(|(_, m)| m.data.len()).sum::<usize>() + self.depth.as_ref().map_or(0, |d| d.data.len() * size_of::<f32>())
    }

    fn of(&self, kinds: &[MatteKind]) -> Vec<&Image<u8>> {
        self.mattes.iter().filter(|(k, _)| kinds.contains(k)).map(|(_, m)| m).collect()
    }

    /// The mattes a shape uses instead of its heuristic (empty: none fits).
    fn for_shape(&self, shape: &MaskShape) -> Vec<&Image<u8>> {
        use MatteKind::*;
        // the whole person: a person matte, else the union of the parts
        let person = || {
            let p = self.of(&[Person]);
            if p.is_empty() { self.of(&[Skin, Hair, Teeth, Glasses]) } else { p }
        };
        match shape {
            MaskShape::Sky => self.of(&[Sky]),
            MaskShape::Subject => person(),
            MaskShape::People { parts, .. } => {
                let wanted: Vec<MatteKind> = parts
                    .iter()
                    .filter_map(|p| {
                        let p = p.to_ascii_lowercase();
                        [("skin", Skin), ("hair", Hair), ("teeth", Teeth), ("glasses", Glasses)]
                            .into_iter()
                            .find(|(n, _)| p.contains(n))
                            .map(|(_, k)| k)
                    })
                    .collect();
                let whole =
                    parts.is_empty() || parts.iter().any(|p| matches!(p.to_ascii_lowercase().as_str(), "person" | "entire person" | "entireperson"));
                // parts without a matte (lips, clothes, …) keep the heuristic
                if whole { person() } else { self.of(&wanted) }
            }
            _ => Vec::new(),
        }
    }
}

pub struct Evaluated {
    /// The mask's id ([`Mask::id`]).
    pub id: u32,
    pub base: Arc<Plane>,
    pub adjust: LocalAdjustments,
}

impl Evaluated {
    pub fn gain(&self) -> f32 {
        amount_gain(self.adjust.amount)
    }

    #[inline]
    pub fn alpha_at(&self, i: usize, gain: f32) -> f32 {
        self.base.data[i] * gain
    }

    pub fn alpha(&self) -> Plane {
        scale_alpha(&self.base, self.adjust.amount)
    }
}

#[inline]
fn smooth(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Filmlab: whether `kept` are the masks [`evaluate`] makes of `masks` for a `w × h` render: the visible ones with
/// components, in order, with the same adjustments, and alphas of that size.
pub fn same_masks(kept: &[Evaluated], masks: &[Mask], w: usize, h: usize) -> bool {
    let mut wanted = masks.iter().filter(|m| m.visible && !m.components.is_empty());
    kept.iter().all(|k| (k.base.width, k.base.height) == (w, h) && wanted.next().is_some_and(|m| m.id == k.id && m.adjust == k.adjust)) && wanted.next().is_none()
}

fn mask_uses_ev(m: &Mask, has_sky_matte: bool) -> bool {
    m.components.iter().any(|c| match &c.shape {
        MaskShape::LuminanceRange { .. } | MaskShape::ColorRange { .. } => true,
        MaskShape::Sky => !has_sky_matte,
        _ => false,
    })
}

fn hash_f64(v: f64, h: &mut impl std::hash::Hasher) {
    v.to_bits().hash(h);
}

fn hash_point(p: Point, h: &mut impl std::hash::Hasher) {
    hash_f64(p.x, h);
    hash_f64(p.y, h);
}

fn hash_seg(seg: &SegMask, h: &mut impl std::hash::Hasher) {
    seg.side.hash(h);
    seg.data.as_bytes().hash(h);
    if let Some(r) = seg.rect {
        1u8.hash(h);
        for v in r {
            hash_f64(v, h);
        }
    } else {
        0u8.hash(h);
    }
}

fn hash_shape(shape: &MaskShape, h: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    std::mem::discriminant(shape).hash(h);
    match shape {
        MaskShape::Linear { start, end } => {
            hash_point(*start, h);
            hash_point(*end, h);
        }
        MaskShape::Radial { center, rx, ry, angle, feather, invert } => {
            hash_point(*center, h);
            hash_f64(*rx, h);
            hash_f64(*ry, h);
            hash_f64(*angle, h);
            hash_f64(*feather, h);
            invert.hash(h);
        }
        MaskShape::Brush { strokes } => {
            strokes.len().hash(h);
            for s in strokes {
                hash_f64(s.size, h);
                hash_f64(s.feather, h);
                hash_f64(s.flow, h);
                hash_f64(s.density, h);
                s.erase.hash(h);
                s.auto_mask.hash(h);
                s.points.len().hash(h);
                for p in &s.points {
                    hash_point(*p, h);
                }
            }
        }
        MaskShape::LuminanceRange { lo, hi, lo_feather, hi_feather } => {
            hash_f64(*lo, h);
            hash_f64(*hi, h);
            hash_f64(*lo_feather, h);
            hash_f64(*hi_feather, h);
        }
        MaskShape::ColorRange { samples, refine } => {
            samples.len().hash(h);
            for s in samples {
                for v in s {
                    hash_f64(*v, h);
                }
            }
            hash_f64(*refine, h);
        }
        MaskShape::Object { hint, exclude, seg, detail, edge } => {
            hint.len().hash(h);
            for p in hint {
                hash_point(*p, h);
            }
            exclude.len().hash(h);
            for p in exclude {
                hash_point(*p, h);
            }
            if let Some(s) = seg {
                1u8.hash(h);
                hash_seg(s, h);
            } else {
                0u8.hash(h);
            }
            detail.len().hash(h);
            for d in detail {
                hash_seg(d, h);
            }
            hash_f64(*edge, h);
        }
        MaskShape::Prompt { text, seg, detail, edge } => {
            text.hash(h);
            if let Some(s) = seg {
                1u8.hash(h);
                hash_seg(s, h);
            } else {
                0u8.hash(h);
            }
            detail.len().hash(h);
            for d in detail {
                hash_seg(d, h);
            }
            hash_f64(*edge, h);
        }
        MaskShape::People { parts, .. } => {
            parts.hash(h);
        }
        MaskShape::DepthRange { lo, hi, feather } => {
            hash_f64(*lo, h);
            hash_f64(*hi, h);
            hash_f64(*feather, h);
        }
        MaskShape::Sky | MaskShape::Subject | MaskShape::Background | MaskShape::Landscape { .. } => {}
    }
}

fn mask_base_key(m: &Mask, w: usize, h: usize, ev: f32, mattes: Option<&Mattes>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h_val = std::collections::hash_map::DefaultHasher::new();
    let mattes_rev = mattes.map_or(0, Mattes::revision);
    let has_sky_matte = mattes.is_some_and(|mt| !mt.of(&[MatteKind::Sky]).is_empty());
    (m.id, w, h, m.refine.to_bits(), m.invert, mattes_rev).hash(&mut h_val);
    if mask_uses_ev(m, has_sky_matte) {
        ev.to_bits().hash(&mut h_val);
    }
    m.components.len().hash(&mut h_val);
    for comp in &m.components {
        std::mem::discriminant(&comp.op).hash(&mut h_val);
        comp.invert.hash(&mut h_val);
        hash_shape(&comp.shape, &mut h_val);
    }
    h_val.finish()
}

fn mask_has_seg(m: &Mask) -> bool {
    m.components.iter().any(|c| matches!(&c.shape, MaskShape::Object { seg: Some(_), .. } | MaskShape::Prompt { seg: Some(_), .. }))
}

fn seg_feather(m: &Mask) -> f32 {
    m.components
        .iter()
        .filter_map(|c| match &c.shape {
            MaskShape::Object { seg, detail, edge, .. } | MaskShape::Prompt { seg, detail, edge, .. } if seg.is_some() || !detail.is_empty() => {
                Some((*edge / 100.0).clamp(0.0, 1.0) as f32)
            }
            _ => None,
        })
        .fold(0.0, f32::max)
}

fn seg_cell_px(m: &Mask, frame: &Frame, w: usize) -> f32 {
    let long = frame_px(frame, w).max(1.0);
    let mut finest = long / 288.0;
    for comp in &m.components {
        let (seg, detail) = match &comp.shape {
            MaskShape::Object { seg, detail, .. } | MaskShape::Prompt { seg, detail, .. } => (seg.as_ref(), detail.as_slice()),
            _ => continue,
        };
        if let Some(s) = seg {
            let span = s.bounds().map_or(1.0, |r| (r[2] - r[0]).max(r[3] - r[1])) as f32;
            finest = finest.min((long * span) / s.side.max(1) as f32);
        }
        for d in detail {
            let span = d.bounds().map_or(1.0, |r| (r[2] - r[0]).max(r[3] - r[1])) as f32;
            finest = finest.min((long * span) / d.side.max(1) as f32);
        }
    }
    finest
}

#[allow(clippy::too_many_arguments)]
fn evaluate_base(m: &Mask, frame: &Frame, w: usize, h: usize, img: &Rgb32f, log_l: &Plane, ev: f32, mattes: Option<&Mattes>) -> Plane {
    let mut alpha = Plane::new(w, h);
    let mut first = true;
    for comp in &m.components {
        if crate::stop::stopped() {
            return alpha;
        }
        let mut c = shape_alpha(&comp.shape, frame, w, h, img, log_l, ev, mattes);
        if comp.invert {
            c.data.par_iter_mut().for_each(|v| *v = 1.0 - *v);
        }
        if first && comp.op != MaskOp::Intersect {
            alpha = c;
            first = false;
            continue;
        }
        alpha.data.par_iter_mut().zip(c.data.par_iter()).for_each(|(a, c)| {
            *a = match comp.op {
                MaskOp::Add => a.max(*c),
                MaskOp::Subtract => *a * (1.0 - c),
                MaskOp::Intersect => *a * c,
            };
        });
        first = false;
    }
    if m.refine > 0.0 && !crate::stop::stopped() {
        let k = (m.refine / 100.0).clamp(0.0, 1.0) as f32;
        if mask_has_seg(m) {
            let cell = seg_cell_px(m, frame, w);
            alpha = refine_seg_alpha(img, &alpha, cell, k);
        } else {
            let sigma = (0.04 * frame.output_long(w, h) as f32 * k).max(1.0);
            let refined = guided_cross(log_l, &alpha, sigma, 0.02);
            alpha.data.par_iter_mut().zip(refined.data.par_iter()).for_each(|(a, r)| *a += (r - *a) * k.sqrt());
        }
    }
    let feather = seg_feather(m);
    if feather > 0.0 && !crate::stop::stopped() {
        smooth_plane(&mut alpha, feather * 0.015 * frame_px(frame, w));
    }
    if m.invert {
        alpha.data.par_iter_mut().for_each(|v| *v = 1.0 - *v);
    }
    alpha
}

fn amount_gain(amount: f64) -> f32 {
    let amt = (amount / 100.0) as f32;
    if (amt - 1.0).abs() > 1e-6 { amt } else { 1.0 }
}

fn scale_plane(alpha: &mut Plane, amount: f64) {
    let gain = amount_gain(amount);
    if gain != 1.0 {
        alpha.data.par_iter_mut().for_each(|v| *v *= gain);
    }
}

fn scale_alpha(base: &Plane, amount: f64) -> Plane {
    let mut alpha = base.clone();
    scale_plane(&mut alpha, amount);
    alpha
}

/// The visible masks with components, evaluated in order (`mattes`: the source's, see [`Mattes`]).
#[allow(clippy::too_many_arguments)]
pub fn evaluate(masks: &[Mask], frame: &Frame, w: usize, h: usize, img: &Rgb32f, log_l: &Plane, ev: f32, mattes: Option<&Mattes>) -> Vec<Evaluated> {
    masks
        .iter()
        .filter(|m| m.visible && !m.components.is_empty())
        .map(|m| Evaluated { id: m.id, base: Arc::new(evaluate_base(m, frame, w, h, img, log_l, ev, mattes)), adjust: m.adjust })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_cached(
    masks: &[Mask],
    frame: &Frame,
    w: usize,
    h: usize,
    img: &Rgb32f,
    log_l: &Plane,
    ev: f32,
    mattes: Option<&Mattes>,
    cache: &mut Vec<(u64, Arc<Plane>)>,
) -> Vec<Evaluated> {
    let mut next_cache = Vec::with_capacity(masks.len());
    let mut out = Vec::with_capacity(masks.len());
    for m in masks.iter().filter(|m| m.visible && !m.components.is_empty()) {
        if crate::stop::stopped() {
            return out;
        }
        let key = mask_base_key(m, w, h, ev, mattes);
        let base = match cache.iter().find(|(k, p)| *k == key && (p.width, p.height) == (w, h)) {
            Some((_, p)) => p.clone(),
            None => {
                let p = Arc::new(evaluate_base(m, frame, w, h, img, log_l, ev, mattes));
                if crate::stop::stopped() {
                    return out;
                }
                p
            }
        };
        next_cache.push((key, base.clone()));
        out.push(Evaluated { id: m.id, base, adjust: m.adjust });
    }
    *cache = next_cache;
    out
}

/// The alpha plane of mask `m` (whether visible or not): its components combined, inverted and
/// scaled by its amount.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_one(m: &Mask, frame: &Frame, w: usize, h: usize, img: &Rgb32f, log_l: &Plane, ev: f32, mattes: Option<&Mattes>) -> Plane {
    let mut alpha = evaluate_base(m, frame, w, h, img, log_l, ev, mattes);
    scale_plane(&mut alpha, m.adjust.amount);
    alpha
}

/// Per-pixel positions in long-edge units for output pixel centres.
fn for_each_pos(frame: &Frame, w: usize, h: usize, out: &mut Plane, f: impl Fn(Point, usize) -> f32 + Sync + Send) {
    let m = frame.out_to_norm(w, h);
    let (ow, oh, l) = (frame.ow, frame.oh, frame.ow.max(frame.oh));
    for_rows(&mut out.data, w, |y, row| {
        for (x, v) in row.iter_mut().enumerate() {
            let n = m.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
            *v = f(Point::new(n.x * ow / l, n.y * oh / l), y * w + x);
        }
    });
}

/// The alpha plane of one component shape. AI shapes use the source's matching `mattes`, if any.
#[allow(clippy::too_many_arguments)]
pub fn shape_alpha(shape: &MaskShape, frame: &Frame, w: usize, h: usize, img: &Rgb32f, log_l: &Plane, ev: f32, mattes: Option<&Mattes>) -> Plane {
    let fitting = mattes.map(|m| m.for_shape(shape)).unwrap_or_default();
    if !fitting.is_empty() {
        return matte_alpha(&fitting, frame, w, h);
    }
    let mut out = Plane::new(w, h);
    let to_long = |p: Point| frame.norm_to_long(p);
    // `img`/`log_l` are before exposure: range masks select on the exposed values.
    let gain = ev.exp2();
    match shape {
        MaskShape::Linear { start, end } => {
            let (a, b) = (to_long(*start), to_long(*end));
            let d = b - a;
            let len2 = d.dot(d).max(1e-12);
            for_each_pos(frame, w, h, &mut out, |p, _| {
                let t = ((p - a).dot(d) / len2) as f32;
                1.0 - smooth(0.0, 1.0, t)
            });
        }
        MaskShape::Radial { center, rx, ry, angle, feather, invert } => {
            let c = to_long(*center);
            let (s, co) = (-angle.to_radians()).sin_cos();
            let f = (*feather / 100.0).clamp(0.0, 1.0) as f32;
            let (rx, ry) = (rx.max(1e-6), ry.max(1e-6));
            let inv = *invert;
            for_each_pos(frame, w, h, &mut out, |p, _| {
                let d = p - c;
                let (x, y) = (d.x * co - d.y * s, d.x * s + d.y * co);
                let r = ((x / rx).powi(2) + (y / ry).powi(2)).sqrt() as f32;
                let a = 1.0 - smooth(1.0 - f.max(0.01), 1.0, r);
                if inv { 1.0 - a } else { a }
            });
        }
        MaskShape::Brush { strokes } => rasterize_brush(strokes, frame, w, h, img, log_l, &mut out),
        MaskShape::LuminanceRange { lo, hi, lo_feather, hi_feather } => {
            let (lo, hi, lf, hf) = (*lo as f32, *hi as f32, (*lo_feather as f32).max(1e-3), (*hi_feather as f32).max(1e-3));
            out.data.par_iter_mut().zip(log_l.data.par_iter()).for_each(|(v, l)| {
                // map log luminance to a 0..1 perceptual scale (−8..+4 EV)
                let y = ((l + ev + 8.0) / 12.0).clamp(0.0, 1.0);
                *v = smooth(lo - lf, lo, y) * (1.0 - smooth(hi, hi + hf, y));
            });
        }
        MaskShape::ColorRange { samples, refine } => {
            let tol = color_range_tolerance(*refine);
            let samples: Vec<[f32; 3]> = samples.iter().map(|s| [s[0] as f32, s[1] as f32, s[2] as f32]).collect();
            // why: Filmlab: pixel by pixel as before, the rows in parallel (one core took 20 ms at fit, ~170 at full size)
            out.data.par_iter_mut().zip(img.data.par_iter()).with_min_len(4096).for_each(|(v, c)| {
                let lab = lightcraft_color::perceptual::oklab_from_2020(tonemap_for_select(c.map(|v| v * gain)));
                let d = samples
                    .iter()
                    .map(|s| ((lab[1] - s[1]).powi(2) + (lab[2] - s[2]).powi(2) + 0.25 * (lab[0] - s[0]).powi(2)).sqrt())
                    .fold(f32::MAX, f32::min);
                *v = 1.0 - smooth(tol * 0.5, tol, d);
            });
        }
        MaskShape::Sky => {
            // Classical sky heuristic until the segmenter lands (M12): bright, smooth, blue-ish or
            // unsaturated, and connected to the top of the frame.
            let m = frame.out_to_norm(w, h);
            out.data.par_iter_mut().enumerate().with_min_len(4096).for_each(|(i, v)| {
                let (x, y) = (i % w, i / w);
                let n = m.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
                let c = img.data[i].map(|v| v * gain);
                let l = log_l.data[i] + ev;
                let blue = (c[2] - c[0]).max(0.0) / (c[2] + 1e-4);
                let top = 1.0 - smooth(0.25, 0.7, n.y as f32);
                *v = top * smooth(-3.5, -1.0, l) * (0.4 + 0.6 * smooth(0.0, 0.3, blue).max(smooth(0.0, 1.5, l)));
            });
            smooth_plane(&mut out, 0.01 * frame_px(frame, w));
        }
        MaskShape::Object { seg, detail, edge, .. } | MaskShape::Prompt { seg, detail, edge, .. } if seg.is_some() || !detail.is_empty() => {
            let choke = (*edge / 100.0).clamp(-1.0, 0.0) as f32;
            let logit = SegLogit { bias: CHOKE_BIAS * choke, gain: 1.0 - 7.0 * choke };
            sample_seg(seg.as_ref(), detail, logit, frame, w, h, &mut out);
        }
        // not computed yet (no clicks, or a build without the model): nothing selected
        MaskShape::Object { hint, .. } if hint.is_empty() => {}
        MaskShape::Prompt { .. } => {}
        MaskShape::Subject | MaskShape::Object { .. } | MaskShape::People { .. } => {
            // Saliency heuristic: centre-weighted local contrast (replaced by the segmenter in M12).
            let m = frame.out_to_norm(w, h);
            let blur = lightcraft_raster::blur::gaussian(log_l, 0.03 * frame_px(frame, w));
            out.data.par_iter_mut().enumerate().with_min_len(4096).for_each(|(i, v)| {
                let (x, y) = (i % w, i / w);
                let n = m.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
                let d = (((n.x - 0.5) / 0.35).powi(2) + ((n.y - 0.55) / 0.4).powi(2)).sqrt() as f32;
                let contrast = (log_l.data[i] - blur.data[i]).abs();
                *v = (1.0 - smooth(0.6, 1.0, d)) * (0.5 + 0.5 * smooth(0.05, 0.6, contrast));
            });
            smooth_plane(&mut out, 0.015 * frame_px(frame, w));
        }
        MaskShape::Background => {
            let mut s = shape_alpha(&MaskShape::Subject, frame, w, h, img, log_l, ev, mattes);
            s.data.iter_mut().for_each(|v| *v = 1.0 - *v);
            out = s;
        }
        MaskShape::DepthRange { lo, hi, feather } => {
            if let Some(depth) = mattes.and_then(Mattes::depth) {
                out = depth_range_alpha(depth, DepthBand::new(*lo, *hi, *feather), frame, w, h, img);
            }
        }
        MaskShape::Landscape { .. } => {}
    }
    out
}

#[derive(Clone, Copy)]
struct DepthBand {
    lo: f32,
    hi: f32,
    feather: f32,
}

impl DepthBand {
    fn new(lo: f64, hi: f64, feather: f64) -> DepthBand {
        let (lo, hi) = (lo.min(hi) as f32, lo.max(hi) as f32);
        DepthBand { lo, hi, feather: (feather as f32).max(1e-3) }
    }

    fn alpha(self, d: f32) -> f32 {
        smooth(self.lo - self.feather, self.lo, d) * (1.0 - smooth(self.hi, self.hi + self.feather, d))
    }
}

fn depth_range_alpha(depth: &Image<f32>, band: DepthBand, frame: &Frame, w: usize, h: usize, img: &Rgb32f) -> Plane {
    let mut out = Plane::new(w, h);
    resample_source(depth, frame, w, h, &mut out, |v, d| *v = band.alpha(d));
    let radius = (frame.px_per_long(w) / 256.0).round().clamp(2.0, 8.0) as usize;
    let snap = Snap { radius, eps: 3e-4 };
    tiled(img, &out, snap.reach(), snap.halo(), |img, alpha| snap.run(img, alpha))
}

#[derive(Clone, Copy)]
struct Snap {
    radius: usize,
    eps: f32,
}

impl Snap {
    fn reach(self) -> usize {
        band_reach(self.radius)
    }

    fn halo(self) -> usize {
        band_reach(self.radius).max(2 * self.radius)
    }

    fn run(self, img: &Rgb32f, alpha: &[f32]) -> Vec<f32> {
        let (w, h) = (img.width, img.height);
        let guide = ColorGuide::from_rgb(img, w, h);
        let band = boundary_band(alpha, w, h, self.radius);
        guided_color_pass(&guide, alpha, &band, GuidedPass { radius: self.radius, eps: self.eps, blend: 1.0 })
    }
}

/// A decoded [`SegMask`]: its logits and the normalized rectangle they cover.
struct SegGrid {
    logits: Vec<f32>,
    side: usize,
    r: [f64; 4],
}

impl SegGrid {
    fn new(seg: &SegMask) -> Option<SegGrid> {
        Some(SegGrid { logits: seg.logits()?, side: seg.side as usize, r: seg.bounds()? })
    }

    fn contains(&self, n: Point) -> bool {
        n.x >= self.r[0] && n.x <= self.r[2] && n.y >= self.r[1] && n.y <= self.r[3]
    }

    fn inv_area(&self) -> f32 {
        let area = ((self.r[2] - self.r[0]) * (self.r[3] - self.r[1])).max(0.005) as f32;
        1.0 / area
    }

    fn border_weight(&self, n: Point) -> f32 {
        const TAPER: f32 = 0.14;
        let rw = (self.r[2] - self.r[0]).max(1e-6);
        let rh = (self.r[3] - self.r[1]).max(1e-6);
        let u = ((n.x - self.r[0]) / rw) as f32;
        let v = ((n.y - self.r[1]) / rh) as f32;
        let wx0 = if self.r[0] > 1e-4 { smooth(0.0, TAPER, u) } else { 1.0 };
        let wx1 = if self.r[2] < 1.0 - 1e-4 { smooth(0.0, TAPER, 1.0 - u) } else { 1.0 };
        let wy0 = if self.r[1] > 1e-4 { smooth(0.0, TAPER, v) } else { 1.0 };
        let wy1 = if self.r[3] < 1.0 - 1e-4 { smooth(0.0, TAPER, 1.0 - v) } else { 1.0 };
        wx0.min(wx1).min(wy0).min(wy1)
    }

    fn logit(&self, n: Point) -> f32 {
        let side = self.side;
        let at = |x: usize, y: usize| self.logits.get(y.min(side - 1) * side + x.min(side - 1)).copied().unwrap_or(-16.0);
        let u = (n.x - self.r[0]) / (self.r[2] - self.r[0]);
        let v = (n.y - self.r[1]) / (self.r[3] - self.r[1]);
        let (fx, fy) = ((u * side as f64 - 0.5) as f32, (v * side as f64 - 0.5) as f32);
        let (fx, fy) = (fx.clamp(0.0, (side - 1) as f32), fy.clamp(0.0, (side - 1) as f32));
        let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let top = at(x0, y0) * (1.0 - tx) + at(x0 + 1, y0) * tx;
        let bot = at(x0, y0 + 1) * (1.0 - tx) + at(x0 + 1, y0 + 1) * tx;
        top * (1.0 - ty) + bot * ty
    }
}

const CHOKE_BIAS: f32 = 2.0;

#[derive(Clone, Copy)]
struct SegLogit {
    bias: f32,
    gain: f32,
}

fn sample_seg(seg: Option<&SegMask>, detail: &[SegMask], logit: SegLogit, frame: &Frame, w: usize, h: usize, out: &mut Plane) {
    let coarse = seg.and_then(SegGrid::new);
    let patches: Vec<SegGrid> = detail.iter().take(lightcraft_develop::segmask::MAX_DETAIL).filter_map(SegGrid::new).collect();
    if coarse.is_none() && patches.is_empty() {
        return;
    }
    let m = frame.out_to_norm(w, h);
    for_rows(&mut out.data, w, |y, row| {
        for (x, v) in row.iter_mut().enumerate() {
            let n = m.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
            let base = coarse.as_ref().filter(|c| c.contains(n)).map(|c| c.logit(n));
            let mut fine_sum = 0.0f32;
            let mut w_sum = 0.0f32;
            let mut w_max = 0.0f32;
            let mut fine_any = None;
            for p in &patches {
                if p.contains(n) {
                    let fl = p.logit(n);
                    let bw = p.border_weight(n);
                    fine_any = Some(fine_any.map_or(fl, |prev: f32| prev.max(fl)));
                    if bw > 0.0 {
                        let wt = bw * p.inv_area();
                        fine_sum += fl * wt;
                        w_sum += wt;
                        w_max = w_max.max(bw);
                    }
                }
            }
            let l = match (base, w_sum > 0.0, fine_any) {
                (Some(b), true, _) => b + w_max * ((fine_sum / w_sum) - b),
                (Some(b), false, _) => b,
                (None, _, Some(f)) => f,
                (None, _, None) => -16.0,
            };
            let raw = 1.0 / (1.0 + (-(l + logit.bias) * logit.gain).exp());
            *v = ((raw - 0.03) / 0.94).clamp(0.0, 1.0);
        }
    });
}

fn frame_px(frame: &Frame, w: usize) -> f32 {
    frame.px_per_long(w) as f32
}

fn smooth_plane(p: &mut Plane, sigma: f32) {
    *p = lightcraft_raster::blur::gaussian(p, sigma.max(0.5));
}

/// The union (max) of `mattes` (0..255, over the EXIF-oriented source) at output resolution,
/// sampled like the image: user orientation, lens / perspective warp, crop and flips; area-averaged
/// first when the output is much smaller than the matte, bilinear otherwise.
fn matte_alpha(mattes: &[&Image<u8>], frame: &Frame, w: usize, h: usize) -> Plane {
    let mut out = Plane::new(w, h);
    for m in mattes {
        resample_source(m, frame, w, h, &mut out, |v, s| *v = v.max(s / 255.0));
    }
    out
}

fn resample_source<T>(src: &Image<T>, frame: &Frame, w: usize, h: usize, out: &mut Plane, put: impl Fn(&mut f32, f32) + Sync + Send)
where
    T: Copy + Default + Send + Sync + Into<f32>,
{
    let o2t = frame.out_to_oriented(w, h);
    let ppl = frame.px_per_long(w).max(1e-9);
    let oriented = if frame.orient == Orientation::Normal { std::borrow::Cow::Borrowed(src) } else { std::borrow::Cow::Owned(src.oriented(frame.orient)) };
    let k = oriented.width as f64 / frame.ow * frame.ow.max(frame.oh) / ppl;
    let base = box_down(&oriented, if k >= 2.0 { (k.floor() as usize).min(64) } else { 1 });
    let (sx, sy) = ((base.width as f64 / frame.ow) as f32, (base.height as f64 / frame.oh) as f32);
    for_rows(&mut out.data, w, |y, row| {
        for (x, v) in row.iter_mut().enumerate() {
            let s = match &frame.warp {
                Some(wp) => {
                    let Some((_, s)) = wp.frame(&o2t, x, y) else {
                        continue;
                    };
                    s
                }
                None => o2t.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5)),
            };
            put(v, bilinear(&base, s.x as f32 * sx, s.y as f32 * sy));
        }
    });
}

/// `m` area-averaged by `f × f` (values kept); `f == 1` converts only.
fn box_down<T: Copy + Sync + Into<f32>>(m: &Image<T>, f: usize) -> Plane {
    let f = f.max(1);
    let (bw, bh) = (m.width.div_ceil(f).max(1), m.height.div_ceil(f).max(1));
    let mut out = Plane::new(bw, bh);
    for_rows(&mut out.data, bw, |by, row| {
        let rows = by * f..((by + 1) * f).min(m.height);
        for (bx, v) in row.iter_mut().enumerate() {
            let cols = bx * f..((bx + 1) * f).min(m.width);
            let (mut sum, mut n) = (0.0f64, 0u32);
            for y in rows.clone() {
                for x in cols.clone() {
                    sum += f64::from(m.data.get(y * m.width + x).map_or(0.0, |&v| v.into()));
                    n += 1;
                }
            }
            *v = sum as f32 / n.max(1) as f32;
        }
    });
    out
}

/// Bilinear sample at continuous pixel coordinates (pixel centres at +0.5), edges extended.
fn bilinear(p: &Plane, x: f32, y: f32) -> f32 {
    // (held a pixel outside, which reads the same edge: an infinite coordinate reads the edge
    // instead of a NaN weight and a neighbour index past isize::MAX)
    let (fx, fy) = (x.clamp(-1.0, p.width as f32 + 1.0) - 0.5, y.clamp(-1.0, p.height as f32 + 1.0) - 0.5);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - x0, fy - y0);
    let (x0, y0) = (x0 as isize, y0 as isize);
    let a = p.get_clamped(x0, y0) + (p.get_clamped(x0 + 1, y0) - p.get_clamped(x0, y0)) * tx;
    let b = p.get_clamped(x0, y0 + 1) + (p.get_clamped(x0 + 1, y0 + 1) - p.get_clamped(x0, y0 + 1)) * tx;
    a + (b - a) * ty
}

/// A rough display mapping for colour picking (so samples taken on screen match).
pub(crate) fn tonemap_for_select(c: [f32; 3]) -> [f32; 3] {
    c.map(|v| v / (1.0 + v))
}

/// Colour range: the OkLab distance (a, b at full weight, L at a quarter) at which a pixel leaves
/// the selection for a Refine amount of 0..100. A pixel is fully selected up to half of it and
/// fades out over the other half (CPU here, `mask.wgsl` kind 3; both take this value).
///
/// Issue #157: `0.04 + 0.16·refine` selected the whole photo. Through [`tonemap_for_select`] a
/// slightly teal mid-grey (sRGB 120,150,155) and a neutral light grey (200,198,195) are only ~0.063
/// apart — L 0.60 vs 0.72, a/b ≤ 0.02 — so at the default Refine 50 (full selection below 0.06)
/// the grey patch was 99 % selected, and at Refine 85 / 100 still most of it. A JND is ~0.01 on
/// this scale, so Refine 50 now holds a surface up to ~2 JND from its sample and drops everything
/// beyond ~4.5 (full to 0.0225, gone at 0.045); Refine 85 is gone at 0.066, past that grey patch;
/// Refine 100 reaches 0.075 and Refine 0 is the sample's own shade (full to 0.0075, gone at 0.015).
pub fn color_range_tolerance(refine: f64) -> f32 {
    0.015 + 0.06 * (refine / 100.0).clamp(0.0, 1.0) as f32
}

/// A brush stroke resolved to output pixels: dab centres (spacing r/4 along the path), radius,
/// hard-core radius, flow and density (0..1), and whether it erases.
pub struct BrushDabs {
    pub dabs: Vec<Point>,
    pub r: f64,
    pub hard: f64,
    pub flow: f32,
    pub density: f32,
    pub erase: bool,
    /// Auto Mask: paint only pixels like the one under each dab, then snap to edges.
    pub auto: bool,
    /// Pen pressure (0..1) of each dab, parallel to `dabs`; empty when the stroke has no pressure data (full pressure).
    pub pressure: Vec<f32>,
}

impl BrushDabs {
    /// Radius, hard core and flow of dab `i`, pen pressure applied ([`pressure_radius`], [`pressure_flow`]).
    pub fn dab(&self, i: usize) -> (f64, f64, f32) {
        match self.pressure.get(i) {
            Some(&p) => {
                let r = pressure_radius(self.r, p);
                (r, if self.r > 0.0 { self.hard * r / self.r } else { self.hard }, pressure_flow(self.flow, p))
            }
            None => (self.r, self.hard, self.flow),
        }
    }
}

/// The radius of a dab of a brush of radius `r` (pixels) painted at pen pressure `p` (0..1): from a tenth of the
/// brush at the lightest touch to the full brush at full pressure, never below half a pixel.
#[inline]
pub fn pressure_radius(r: f64, p: f32) -> f64 {
    let p = if p.is_nan() { 1.0 } else { f64::from(p.clamp(0.0, 1.0)) };
    (r * (0.1 + 0.9 * p)).max(0.5).min(r.max(0.5))
}

/// The flow (0..1) of a dab painted at pen pressure `p` (0..1): proportional to the pressure.
#[inline]
pub fn pressure_flow(flow: f32, p: f32) -> f32 {
    let p = if p.is_nan() { 1.0 } else { p.clamp(0.0, 1.0) };
    flow * p
}

/// Pressures for the `added` dabs [`push_dabs`] just laid from a sample at pressure `from` to one at `to`: evenly
/// interpolated, the last one at `to`, as the dabs themselves are placed.
pub fn push_pressures(pressure: &mut Vec<f32>, added: usize, from: f32, to: f32) {
    for k in 1..=added {
        pressure.push(from + (to - from) * k as f32 / added as f32);
    }
}

/// Output pixels a brush sample must move from the last dab to count as movement: below this the
/// pointer is held still (the same screen position mapped again, up to float rounding).
const STATIONARY_PX: f64 = 1e-6;

/// The dabs of stroke `s` in a `w × h` output.
pub fn brush_dabs(s: &BrushStroke, frame: &Frame, w: usize, h: usize) -> BrushDabs {
    let to_out = frame.norm_to_out(w, h);
    let ppl = frame.px_per_long(w);
    let r = (s.size * ppl).max(0.5);
    let hard = r * (1.0 - (s.feather / 100.0).clamp(0.0, 1.0));
    // Densify the path so dabs overlap (spacing r/4). Coverage builds up by passes, not by how
    // long the button is held: a sample where the pointer hasn't moved (a stationary hold records
    // one per frame) lays no dab, so waiting in place adds nothing (#518).
    let mut dabs: Vec<Point> = Vec::new();
    let mut pressure: Vec<f32> = Vec::new();
    let with_pressure = !s.pressure.is_empty();
    let mut prev = None;
    let mut prev_p = 1.0;
    for (i, p) in s.points.iter().enumerate() {
        let q = to_out.apply(*p);
        let before = dabs.len();
        if push_dabs(&mut dabs, prev, q, r) {
            let pq = s.pressure_at(i);
            if with_pressure {
                // the first dab of the stroke has nothing to interpolate from
                let from = if prev.is_some() { prev_p } else { pq };
                push_pressures(&mut pressure, dabs.len() - before, from, pq);
            }
            prev = Some(q);
            prev_p = pq;
        }
    }
    BrushDabs {
        dabs,
        r,
        hard,
        flow: (s.flow / 100.0).clamp(0.0, 1.0) as f32,
        density: (s.density / 100.0).clamp(0.0, 1.0) as f32,
        erase: s.erase,
        auto: s.auto_mask,
        pressure,
    }
}

/// Distance between consecutive dabs of a brush of radius `r` (pixels): a quarter of the radius,
/// so neighbouring dabs overlap and a stroke reads as continuous however fast it was painted.
#[inline]
pub fn dab_spacing(r: f64) -> f64 {
    (r / 4.0).max(0.5)
}

/// Append the dabs of one path segment, from the previous sample `prev` (already stamped) to `q`,
/// for a brush of radius `r`: evenly spaced at most [`dab_spacing`] apart, ending on `q`. The
/// committed stroke ([`brush_dabs`]) and the live one the UI draws while the button is held place
/// their dabs with this, so they cover the same pixels (issue #517). A sample where the pointer
/// hasn't moved (a stationary hold records one per frame) or that is not a finite point lays
/// nothing, so holding the brush still adds no coverage (#518). Returns whether `q` was stamped;
/// callers move `prev` on only then.
pub fn push_dabs(dabs: &mut Vec<Point>, prev: Option<Point>, q: Point, r: f64) -> bool {
    if !(q.x.is_finite() && q.y.is_finite()) {
        return false;
    }
    if let Some(prev) = prev {
        let dist = prev.dist(q);
        if dist.is_nan() || dist <= STATIONARY_PX {
            return false;
        }
        let n = (dist / dab_spacing(r)).ceil();
        // a hostile or degenerate segment (huge) gets no in-between dabs rather than a huge
        // allocation: 1 M dabs is far more than any on-screen stroke needs
        let n = if n.is_finite() { n.clamp(0.0, 1_000_000.0) as usize } else { 0 };
        for k in 1..n {
            dabs.push(prev.lerp(q, k as f64 / n as f64));
        }
    }
    dabs.push(q);
    true
}

/// How much one dab paints at distance `dd` from its centre: 1 inside the hard core `hard`,
/// smoothly falling to 0 at the radius `r`.
#[inline]
pub fn dab_alpha(dd: f64, r: f64, hard: f64) -> f32 {
    if dd > r {
        0.0
    } else if dd <= hard {
        1.0
    } else {
        1.0 - smooth(hard as f32, r as f32, dd as f32)
    }
}

/// A stroke's coverage `v` after another dab paints `a` there: flow accumulates up to density.
#[inline]
pub fn accumulate(v: f32, a: f32, flow: f32, density: f32) -> f32 {
    (v + a * flow * (1.0 - v)).min(density)
}

/// Auto Mask tolerances: a pixel takes a dab's paint fully up to half of these from the colour
/// under the dab centre, none beyond them (log2 luminance, chromaticity `rgb / Y`).
pub const AUTO_TOL_EV: f32 = 0.5;
pub const AUTO_TOL_CHROMA: f32 = 0.25;

/// Chromaticity `rgb / Y` (as colour noise reduction uses it).
#[inline]
pub fn chromaticity(c: [f32; 3]) -> [f32; 3] {
    let y = lightcraft_color::luminance_2020(c).max(1e-6);
    [c[0] / y, c[1] / y, c[2] / y]
}

/// Auto Mask: how much a pixel (log luminance `l`, chromaticity `ch`) is like the reference.
#[inline]
pub fn auto_similarity(l: f32, ch: [f32; 3], rl: f32, rch: [f32; 3]) -> f32 {
    let dl = (l - rl) / AUTO_TOL_EV;
    let dc = ((ch[0] - rch[0]).powi(2) + (ch[1] - rch[1]).powi(2) + (ch[2] - rch[2]).powi(2)).sqrt() / AUTO_TOL_CHROMA;
    1.0 - smooth(0.5, 1.0, (dl * dl + dc * dc).sqrt())
}

/// The output pixel a dab at `d` samples its reference colour from. The position is taken at f32
/// precision (like the GPU kernel): a dab on a pixel boundary must not fall on either side of it
/// by an f64 rounding error, which depends on where the window of a zoomed view starts.
#[inline]
pub fn dab_pixel(d: Point, w: usize, h: usize) -> usize {
    let x = ((d.x as f32).floor().max(0.0) as usize).min(w - 1);
    let y = ((d.y as f32).floor().max(0.0) as usize).min(h - 1);
    y * w + x
}

/// Guided-filter refinement of an Auto Mask stroke of radius `r` px: (sigma px, epsilon EV²). The
/// stroke keeps the larger of its own and the refined alpha.
pub fn auto_refine(r: f64) -> (f32, f32) {
    ((0.25 * r).max(1.0) as f32, 0.02)
}

/// Guided filter of `p` steered by `guide` (He et al.), clamped to 0..1: `p`'s edges snap to the
/// guide's.
pub fn guided_cross(guide: &Plane, p: &Plane, sigma: f32, eps: f32) -> Plane {
    use lightcraft_raster::blur::gaussian;
    let ((mi, cii), (mp, cip)) = rayon::join(
        || rayon::join(|| gaussian(guide, sigma), || gaussian(&guide.map(|a| a * a), sigma)),
        || rayon::join(|| gaussian(p, sigma), || gaussian(&guide.zip_map(p, |a, b| a * b), sigma)),
    );
    let mut a = Plane::new(p.width, p.height);
    let mut b = Plane::new(p.width, p.height);
    a.data.par_iter_mut().zip(b.data.par_iter_mut()).enumerate().for_each(|(i, (a, b))| {
        let var = (cii.data[i] - mi.data[i] * mi.data[i]).max(0.0);
        let k = (cip.data[i] - mi.data[i] * mp.data[i]) / (var + eps);
        *a = k;
        *b = mp.data[i] - k * mi.data[i];
    });
    let (ma, mb) = rayon::join(|| gaussian(&a, sigma), || gaussian(&b, sigma));
    let mut q = Plane::new(p.width, p.height);
    q.data.par_iter_mut().enumerate().for_each(|(i, q)| *q = (ma.data[i] * guide.data[i] + mb.data[i]).clamp(0.0, 1.0));
    q
}

fn box_mean(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if w == 0 || h == 0 || r == 0 {
        return src.to_vec();
    }
    let mut horiz = vec![0.0f32; w * h];
    horiz.par_chunks_mut(w).enumerate().for_each(|(y, dst)| {
        let row = &src[y * w..(y + 1) * w];
        let mut prefix = Vec::with_capacity(w + 1);
        prefix.push(0.0f64);
        let mut acc = 0.0f64;
        for &v in row {
            acc += f64::from(v);
            prefix.push(acc);
        }
        for (x, slot) in dst.iter_mut().enumerate() {
            let lo = x.saturating_sub(r);
            let hi = (x + r + 1).min(w);
            *slot = ((prefix[hi] - prefix[lo]) / (hi - lo) as f64) as f32;
        }
    });
    let mut out = vec![0.0f32; w * h];
    let mut cols = vec![0.0f64; (h + 1) * w];
    for y in 0..h {
        let prev = y * w;
        let curr = (y + 1) * w;
        let hrow = &horiz[y * w..(y + 1) * w];
        for x in 0..w {
            cols[curr + x] = cols[prev + x] + f64::from(hrow[x]);
        }
    }
    out.par_chunks_mut(w).enumerate().for_each(|(y, dst)| {
        let lo = y.saturating_sub(r);
        let hi = (y + r + 1).min(h);
        let inv = 1.0 / (hi - lo) as f64;
        let p_lo = &cols[lo * w..(lo + 1) * w];
        let p_hi = &cols[hi * w..(hi + 1) * w];
        for x in 0..w {
            dst[x] = ((p_hi[x] - p_lo[x]) * inv) as f32;
        }
    });
    out
}

fn solve_sym3(s00: f32, s01: f32, s02: f32, s11: f32, s12: f32, s22: f32, b: [f32; 3]) -> [f32; 3] {
    let l00 = s00.max(1e-7).sqrt();
    let l10 = s01 / l00;
    let l20 = s02 / l00;
    let l11 = (s11 - l10 * l10).max(1e-7).sqrt();
    let l21 = (s12 - l20 * l10) / l11;
    let l22 = (s22 - l20 * l20 - l21 * l21).max(1e-7).sqrt();
    let y0 = b[0] / l00;
    let y1 = (b[1] - l10 * y0) / l11;
    let y2 = (b[2] - l20 * y0 - l21 * y1) / l22;
    let x2 = y2 / l22;
    let x1 = (y1 - l21 * x2) / l11;
    let x0 = (y0 - l10 * x1 - l20 * x2) / l00;
    [x0, x1, x2]
}

struct ColorGuide {
    w: usize,
    h: usize,
    g0: Vec<f32>,
    g1: Vec<f32>,
    g2: Vec<f32>,
}

struct GuidedPass {
    radius: usize,
    eps: f32,
    blend: f32,
}

impl ColorGuide {
    fn from_rgb(img: &Rgb32f, w: usize, h: usize) -> Self {
        let n = w * h;
        let mut g0 = vec![0.0f32; n];
        let mut g1 = vec![0.0f32; n];
        let mut g2 = vec![0.0f32; n];
        g0.par_chunks_mut(w)
            .zip(g1.par_chunks_mut(w))
            .zip(g2.par_chunks_mut(w))
            .enumerate()
            .for_each(|(y, ((r0, r1), r2))| {
                let row = y * w;
                for x in 0..w {
                    let c = img.data[row + x].map(|v| {
                        let v = v.max(0.0);
                        v / (1.0 + v)
                    });
                    let lab = lightcraft_color::perceptual::oklab_from_2020(c);
                    r0[x] = lab[0];
                    r1[x] = lab[1] * 2.0;
                    r2[x] = lab[2] * 2.0;
                }
            });
        ColorGuide { w, h, g0, g1, g2 }
    }
}

fn boundary_band(alpha: &[f32], w: usize, h: usize, radius: usize) -> Vec<f32> {
    let mut seed = vec![0.0f32; w * h];
    seed.par_chunks_mut(w).enumerate().for_each(|(y, row_out)| {
        let row = y * w;
        for (x, slot) in row_out.iter_mut().enumerate() {
            let i = row + x;
            let a = alpha[i];
            let uncertain = (1.0 - (2.0 * a - 1.0).abs()).clamp(0.0, 1.0);
            let mut crossing = uncertain > 0.06;
            if !crossing && x + 1 < w && (a >= 0.5) != (alpha[i + 1] >= 0.5) {
                crossing = true;
            }
            if !crossing && y + 1 < h && (a >= 0.5) != (alpha[i + w] >= 0.5) {
                crossing = true;
            }
            *slot = if crossing { 1.0 } else { uncertain };
        }
    });
    let mut dilated = box_mean(&seed, w, h, radius);
    let scale = (2 * radius + 1) as f32;
    dilated.par_iter_mut().for_each(|v| *v = (*v * scale).min(1.0));
    box_mean(&dilated, w, h, (radius / 3).max(1))
}

fn guided_color_pass(guide: &ColorGuide, src: &[f32], band: &[f32], pass: GuidedPass) -> Vec<f32> {
    let (w, h) = (guide.w, guide.h);
    let GuidedPass { radius, eps, blend } = pass;
    let n = w * h;
    if n == 0 || radius == 0 || blend <= 0.0 {
        return src.to_vec();
    }
    let (m0, m1) = rayon::join(|| box_mean(&guide.g0, w, h, radius), || box_mean(&guide.g1, w, h, radius));
    let (m2, mp) = rayon::join(|| box_mean(&guide.g2, w, h, radius), || box_mean(src, w, h, radius));
    let prod = |a: &[f32], b: &[f32]| -> Vec<f32> {
        let mut out = vec![0.0f32; n];
        out.par_iter_mut().enumerate().for_each(|(i, v)| *v = a[i] * b[i]);
        box_mean(&out, w, h, radius)
    };
    let ((c00, c01), (c02, c11)) = rayon::join(
        || rayon::join(|| prod(&guide.g0, &guide.g0), || prod(&guide.g0, &guide.g1)),
        || rayon::join(|| prod(&guide.g0, &guide.g2), || prod(&guide.g1, &guide.g1)),
    );
    let ((c12, c22), (cp0, (cp1, cp2))) = rayon::join(
        || rayon::join(|| prod(&guide.g1, &guide.g2), || prod(&guide.g2, &guide.g2)),
        || rayon::join(|| prod(&guide.g0, src), || rayon::join(|| prod(&guide.g1, src), || prod(&guide.g2, src))),
    );
    let mut a0 = vec![0.0f32; n];
    let mut a1 = vec![0.0f32; n];
    let mut a2 = vec![0.0f32; n];
    let mut b_coef = vec![0.0f32; n];
    a0.par_iter_mut()
        .zip(a1.par_iter_mut())
        .zip(a2.par_iter_mut())
        .zip(b_coef.par_iter_mut())
        .enumerate()
        .for_each(|(i, (((k0, k1), k2), kb))| {
            let s00 = (c00[i] - m0[i] * m0[i]).max(0.0) + eps;
            let s01 = c01[i] - m0[i] * m1[i];
            let s02 = c02[i] - m0[i] * m2[i];
            let s11 = (c11[i] - m1[i] * m1[i]).max(0.0) + eps;
            let s12 = c12[i] - m1[i] * m2[i];
            let s22 = (c22[i] - m2[i] * m2[i]).max(0.0) + eps;
            let rhs = [cp0[i] - m0[i] * mp[i], cp1[i] - m1[i] * mp[i], cp2[i] - m2[i] * mp[i]];
            let sol = solve_sym3(s00, s01, s02, s11, s12, s22, rhs);
            *k0 = sol[0];
            *k1 = sol[1];
            *k2 = sol[2];
            *kb = mp[i] - sol[0] * m0[i] - sol[1] * m1[i] - sol[2] * m2[i];
        });
    let ((ma0, ma1), (ma2, mb)) = rayon::join(
        || rayon::join(|| box_mean(&a0, w, h, radius), || box_mean(&a1, w, h, radius)),
        || rayon::join(|| box_mean(&a2, w, h, radius), || box_mean(&b_coef, w, h, radius)),
    );
    let mut out = vec![0.0f32; n];
    let k = blend.clamp(0.0, 1.0);
    out.par_iter_mut().enumerate().for_each(|(i, slot)| {
        let bw = smooth(0.015, 0.18, band[i]) * k;
        if bw <= 1e-4 {
            *slot = src[i];
        } else {
            let q = (ma0[i] * guide.g0[i] + ma1[i] * guide.g1[i] + ma2[i] * guide.g2[i] + mb[i]).clamp(0.0, 1.0);
            *slot = src[i] + (q - src[i]) * bw;
        }
    });
    out
}

fn trimap_color_line(guide: &ColorGuide, p: &[f32], collar: &[f32], r_sample: usize, strength: f32) -> Vec<f32> {
    let (w, h) = (guide.w, guide.h);
    let n = w * h;
    if n == 0 || r_sample == 0 || strength <= 1e-3 {
        return p.to_vec();
    }
    let mut sure_fg = vec![0.0f32; n];
    let mut sure_bg = vec![0.0f32; n];
    sure_fg.par_iter_mut().zip(sure_bg.par_iter_mut()).enumerate().for_each(|(i, (f, b))| {
        let outside_collar = 1.0 - smooth(0.015, 0.14, collar[i]);
        let a = p[i].clamp(0.0, 1.0);
        let inv = 1.0 - a;
        *f = a * a * outside_collar;
        *b = inv * inv * outside_collar;
    });
    let wmean = |wt: &[f32], ch: &[f32]| -> Vec<f32> {
        let mut prod = vec![0.0f32; n];
        prod.par_iter_mut().enumerate().for_each(|(i, v)| *v = wt[i] * ch[i]);
        box_mean(&prod, w, h, r_sample)
    };
    let ((swf, (f0, (f1, f2))), (swb, (b0, (b1, b2)))) = rayon::join(
        || {
            rayon::join(
                || box_mean(&sure_fg, w, h, r_sample),
                || rayon::join(|| wmean(&sure_fg, &guide.g0), || rayon::join(|| wmean(&sure_fg, &guide.g1), || wmean(&sure_fg, &guide.g2))),
            )
        },
        || {
            rayon::join(
                || box_mean(&sure_bg, w, h, r_sample),
                || rayon::join(|| wmean(&sure_bg, &guide.g0), || rayon::join(|| wmean(&sure_bg, &guide.g1), || wmean(&sure_bg, &guide.g2))),
            )
        },
    );
    let mut out = vec![0.0f32; n];
    out.par_iter_mut().enumerate().for_each(|(i, slot)| {
        let base = p[i];
        let bw = smooth(0.01, 0.12, collar[i]) * strength;
        if bw <= 1e-4 {
            *slot = base;
            return;
        }
        let sf = swf[i];
        let sb = swb[i];
        if sf < 0.01 || sb < 0.01 {
            *slot = base;
            return;
        }
        let fg = [f0[i] / sf, f1[i] / sf, f2[i] / sf];
        let bg = [b0[i] / sb, b1[i] / sb, b2[i] / sb];
        let d = [fg[0] - bg[0], fg[1] - bg[1], fg[2] - bg[2]];
        let d2 = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
        let dist = d2.sqrt();
        if dist < 0.04 {
            *slot = base;
            return;
        }
        let pix = [guide.g0[i] - bg[0], guide.g1[i] - bg[1], guide.g2[i] - bg[2]];
        let t = ((pix[0] * d[0] + pix[1] * d[1] + pix[2] * d[2]) / (d2 + 1e-5)).clamp(0.0, 1.0);
        let r0 = pix[0] - t * d[0];
        let r1 = pix[1] - t * d[1];
        let r2 = pix[2] - t * d[2];
        let perp = (r0 * r0 + r1 * r1 + r2 * r2).sqrt();
        let sep = smooth(0.04, 0.16, dist);
        let col = 1.0 - smooth(0.28, 0.72, perp / (dist + 0.02));
        let k = bw * sep * col;
        *slot = base + (t - base) * k;
    });
    out
}

fn refine_seg_alpha(img: &Rgb32f, p: &Plane, cell_px: f32, strength: f32) -> Plane {
    if p.width == 0 || p.height == 0 || strength <= 0.0 {
        return p.clone();
    }
    let refine = SegRefine::new(cell_px, strength);
    tiled(img, p, refine.reach(), refine.halo(), |img, alpha| refine.run(img, alpha))
}

#[derive(Clone, Copy)]
struct SegRefine {
    r1: usize,
    r_sample: usize,
    r2: usize,
    snap: f32,
    cl_weight: f32,
}

impl SegRefine {
    fn new(cell_px: f32, strength: f32) -> SegRefine {
        let r1 = (cell_px * (1.5 + 1.0 * strength)).round().clamp(5.0, 28.0) as usize;
        SegRefine {
            r1,
            r_sample: (r1 * 3 + 4).clamp(12, 64),
            r2: (cell_px * 0.45).round().clamp(2.0, 6.0) as usize,
            snap: smooth(0.0, 0.35, strength),
            cl_weight: smooth(0.05, 0.45, strength),
        }
    }

    fn stage1_radius(self) -> usize {
        self.r1.min(12)
    }

    fn reach(self) -> usize {
        band_reach(self.r1) + band_reach(self.r2)
    }

    fn halo(self) -> usize {
        band_reach(self.r1) + self.r_sample + 2 * self.stage1_radius() + band_reach(self.r2).max(2 * self.r2)
    }

    fn run(self, img: &Rgb32f, alpha: &[f32]) -> Vec<f32> {
        let (w, h) = (img.width, img.height);
        let guide = ColorGuide::from_rgb(img, w, h);
        let collar = boundary_band(alpha, w, h, self.r1);
        let snapped = trimap_color_line(&guide, alpha, &collar, self.r_sample, self.cl_weight);
        let stage1 = guided_color_pass(&guide, &snapped, &collar, GuidedPass { radius: self.stage1_radius(), eps: 3e-4, blend: self.snap });
        let band2 = boundary_band(&stage1, w, h, self.r2);
        guided_color_pass(&guide, &stage1, &band2, GuidedPass { radius: self.r2, eps: 8e-5, blend: self.snap })
    }
}

fn band_reach(radius: usize) -> usize {
    1 + radius + (radius / 3).max(1)
}

const REFINE_TILE: usize = 256;
const SMALL_FRAME: usize = 320;
const SETTLED: f32 = 0.005;

#[derive(Clone, Copy)]
struct Rect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl Rect {
    fn grown(self, by: usize, w: usize, h: usize) -> Rect {
        Rect { x0: self.x0.saturating_sub(by), y0: self.y0.saturating_sub(by), x1: (self.x1 + by).min(w), y1: (self.y1 + by).min(h) }
    }

    fn width(self) -> usize {
        self.x1 - self.x0
    }

    fn height(self) -> usize {
        self.y1 - self.y0
    }
}

fn crop<T: Copy + Default + Send + Sync>(src: &Image<T>, r: Rect) -> Image<T> {
    let mut out = Image::<T>::new(r.width(), r.height());
    let rw = r.width();
    out.data.par_chunks_mut(rw).enumerate().for_each(|(j, dst)| {
        let row = (r.y0 + j) * src.width + r.x0;
        dst.copy_from_slice(&src.data[row..row + rw]);
    });
    out
}

fn settled(p: &Plane, r: Rect) -> bool {
    let first = p.data[r.y0 * p.width + r.x0];
    let side = |v: f32| if first <= SETTLED { v <= SETTLED } else { v >= 1.0 - SETTLED };
    (first <= SETTLED || first >= 1.0 - SETTLED) && (r.y0..r.y1).all(|y| p.data[y * p.width + r.x0..y * p.width + r.x1].iter().all(|&v| side(v)))
}

fn tiled(img: &Rgb32f, p: &Plane, reach: usize, halo: usize, run: impl Fn(&Rgb32f, &[f32]) -> Vec<f32> + Sync) -> Plane {
    let (w, h) = (p.width, p.height);
    if w <= SMALL_FRAME && h <= SMALL_FRAME {
        return Plane { width: w, height: h, data: run(img, &p.data) };
    }
    let (tx, ty) = (w.div_ceil(REFINE_TILE), h.div_ceil(REFINE_TILE));
    let refined: Vec<(Rect, Vec<f32>)> = (0..tx * ty)
        .into_par_iter()
        .filter_map(|t| {
            let (x0, y0) = ((t % tx) * REFINE_TILE, (t / tx) * REFINE_TILE);
            let tile = Rect { x0, y0, x1: (x0 + REFINE_TILE).min(w), y1: (y0 + REFINE_TILE).min(h) };
            if crate::stop::stopped() || settled(p, tile.grown(reach, w, h)) {
                return None;
            }
            let window = tile.grown(halo, w, h);
            let q = run(&crop(img, window), &crop(p, window).data);
            let (ox, ww) = (tile.x0 - window.x0, window.width());
            let interior = (tile.y0..tile.y1).flat_map(|y| {
                let row = (y - window.y0) * ww + ox;
                q[row..row + tile.width()].iter().copied()
            });
            Some((tile, interior.collect()))
        })
        .collect();
    let mut out = p.clone();
    for (tile, data) in refined {
        for (j, src) in data.chunks_exact(tile.width()).enumerate() {
            let row = (tile.y0 + j) * w;
            out.data[row + tile.x0..row + tile.x1].copy_from_slice(src);
        }
    }
    out
}

/// Stamp brush strokes into `out` (max-combine; erase strokes subtract). Auto Mask strokes weight
/// each dab by [`auto_similarity`] to the pixel under its centre and are refined with
/// [`guided_cross`] on log luminance.
fn guided_cross_region(guide: &Plane, p: &Plane, sigma: f32, eps: f32, bounds: (usize, usize, usize, usize)) -> Plane {
    let (w, h) = (p.width, p.height);
    let (sx0, sy0, sx1, sy1) = bounds;
    let pad = lightcraft_raster::blur::radii_for(sigma, w, h).map_or(0, |r| 2 * (r[0] + r[1] + r[2]) + 2);
    let bx0 = sx0.saturating_sub(pad);
    let by0 = sy0.saturating_sub(pad);
    let bx1 = (sx1 + pad).min(w);
    let by1 = (sy1 + pad).min(h);
    let (bw, bh) = (bx1.saturating_sub(bx0), by1.saturating_sub(by0));
    if bw == 0 || bh == 0 {
        return Plane::new(w, h);
    }
    if bw * bh * 4 >= w * h * 3 {
        return guided_cross(guide, p, sigma, eps);
    }
    let crop = |src: &Plane| {
        let mut sub = Plane::new(bw, bh);
        sub.data.par_chunks_mut(bw).enumerate().for_each(|(j, dst)| {
            let row = (by0 + j) * w + bx0;
            dst.copy_from_slice(&src.data[row..row + bw]);
        });
        sub
    };
    let sub_q = guided_cross(&crop(guide), &crop(p), sigma, eps);
    let mut full = Plane::new(w, h);
    full.data[by0 * w..by1 * w].par_chunks_mut(w).enumerate().for_each(|(j, dst)| {
        let row = j * bw;
        dst[bx0..bx1].copy_from_slice(&sub_q.data[row..row + bw]);
    });
    full
}

fn rasterize_brush(strokes: &[BrushStroke], frame: &Frame, w: usize, h: usize, img: &Rgb32f, log_l: &Plane, out: &mut Plane) {
    if w == 0 || h == 0 {
        return;
    }
    struct PreparedDab {
        cx: f64,
        cy: f64,
        r: f64,
        r2: f64,
        hard: f64,
        flow: f32,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
        refc: Option<(f32, [f32; 3])>,
    }
    for s in strokes {
        if crate::stop::stopped() {
            return;
        }
        let bd = brush_dabs(s, frame, w, h);
        let (dens, erase, auto) = (bd.density, bd.erase, bd.auto);
        let mut prepared = Vec::with_capacity(bd.dabs.len());
        let (mut sx0, mut sy0, mut sx1, mut sy1) = (w, h, 0usize, 0usize);
        for (k, d) in bd.dabs.iter().enumerate() {
            let (r, hard, flow) = bd.dab(k);
            let x0 = (d.x - r).floor().max(0.0) as usize;
            let x1 = ((d.x + r).ceil().max(0.0) as usize).min(w);
            let y0 = (d.y - r).floor().max(0.0) as usize;
            let y1 = ((d.y + r).ceil().max(0.0) as usize).min(h);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            sx0 = sx0.min(x0);
            sy0 = sy0.min(y0);
            sx1 = sx1.max(x1);
            sy1 = sy1.max(y1);
            let refc = auto.then(|| {
                let j = dab_pixel(*d, w, h);
                (log_l.data[j], chromaticity(img.data[j]))
            });
            prepared.push(PreparedDab { cx: d.x, cy: d.y, r, r2: r * r, hard, flow, x0, x1, y0, y1, refc });
        }
        if sx0 >= sx1 || sy0 >= sy1 {
            continue;
        }
        let bw = sx1 - sx0;
        let bh = sy1 - sy0;
        let chromas: Vec<[f32; 3]> = if auto {
            let mut ch = vec![[0.0f32; 3]; bw * bh];
            ch.par_chunks_mut(bw).enumerate().for_each(|(j, row)| {
                let src = &img.data[(sy0 + j) * w + sx0..(sy0 + j) * w + sx1];
                for (dst, &px) in row.iter_mut().zip(src) {
                    *dst = chromaticity(px);
                }
            });
            ch
        } else {
            Vec::new()
        };
        let mut stroke_alpha = Plane::new(w, h);
        stroke_alpha.data[sy0 * w..sy1 * w].par_chunks_mut(w).enumerate().for_each(|(row_idx, row)| {
            if row_idx & 31 == 0 && crate::stop::stopped() {
                return;
            }
            let y = sy0 + row_idx;
            let py = y as f64 + 0.5;
            let log_row = &log_l.data[y * w..(y + 1) * w];
            let ch_row = if auto { &chromas[row_idx * bw..(row_idx + 1) * bw] } else { &[] };
            for dab in &prepared {
                if y < dab.y0 || y >= dab.y1 {
                    continue;
                }
                let dy = py - dab.cy;
                let dy2 = dy * dy;
                for x in dab.x0..dab.x1 {
                    let dx = (x as f64 + 0.5) - dab.cx;
                    let d2 = dx * dx + dy2;
                    if d2 > dab.r2 {
                        continue;
                    }
                    let dd = d2.sqrt();
                    let mut a = dab_alpha(dd, dab.r, dab.hard);
                    if let Some((rl, rch)) = dab.refc {
                        a *= auto_similarity(log_row[x], ch_row[x - sx0], rl, rch);
                    }
                    row[x] = accumulate(row[x], a, dab.flow, dens);
                }
            }
        });
        if crate::stop::stopped() {
            return;
        }
        if auto {
            let (sigma, eps) = auto_refine(bd.r);
            let q = guided_cross_region(log_l, &stroke_alpha, sigma, eps, (sx0, sy0, sx1, sy1));
            stroke_alpha = stroke_alpha.zip_map(&q, f32::max);
        }
        out.data.par_iter_mut().zip(stroke_alpha.data.par_iter()).for_each(|(o, a)| *o = if erase { *o * (1.0 - a) } else { o.max(*a) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_develop::{DevelopSettings, MaskComponent};

    fn frame(w: usize, h: usize) -> Frame {
        Frame::new(w, h, &DevelopSettings::default(), true)
    }

    #[test]
    fn linear_gradient_ramps() {
        let f = frame(100, 50);
        let img = Rgb32f::new(100, 50);
        let l = Plane::new(100, 50);
        let a = shape_alpha(&MaskShape::Linear { start: Point::new(0.0, 0.0), end: Point::new(1.0, 0.0) }, &f, 100, 50, &img, &l, 0.0, None);
        assert!(a.get(1, 25) > 0.99 && a.get(98, 25) < 0.01);
        assert!((a.get(50, 25) - 0.5).abs() < 0.05);
    }

    #[test]
    fn stored_segmentations_render_at_any_size_and_follow_the_crop() {
        // the left half selected, on a 16² logit grid
        let side = 16;
        let logits: Vec<f32> = (0..side * side).map(|i| if i % side < side / 2 { 12.0 } else { -12.0 }).collect();
        let seg = SegMask::from_logits(side, &logits);
        for shape in [
            MaskShape::Object { hint: vec![Point::new(0.25, 0.5)], exclude: vec![], seg: Some(seg.clone()), detail: vec![], edge: 0.0 },
            MaskShape::Prompt { text: "left".into(), seg: Some(seg.clone()), detail: vec![], edge: 0.0 },
        ] {
            for (w, h) in [(40, 20), (400, 200)] {
                let a = shape_alpha(&shape, &frame(w, h), w, h, &Rgb32f::new(w, h), &Plane::new(w, h), 0.0, None);
                assert!(a.get(1, h / 2) > 0.99 && a.get(w - 2, h / 2) < 0.01, "{w}×{h}");
                if w >= 400 {
                    let soft = (0..w).filter(|x| (0.05..0.95).contains(&a.get(*x, h / 2))).count();
                    assert!((2..30).contains(&soft), "an anti-aliased edge, not a ramp: {soft} px");
                }
            }
        }
        // cropped to the right half: nothing left selected
        let mut d = DevelopSettings::default();
        d.crop.geometry.rect = lightcraft_geom::Rect::from_center(Point::new(0.75, 0.5), 0.5, 1.0);
        let f = Frame::new(40, 20, &d, true);
        let shape = MaskShape::Prompt { text: "left".into(), seg: Some(seg), detail: vec![], edge: 0.0 };
        let a = shape_alpha(&shape, &f, 20, 20, &Rgb32f::new(20, 20), &Plane::new(20, 20), 0.0, None);
        assert!(a.data.iter().all(|v| *v < 0.05));
    }

    #[test]
    fn detail_patches_replace_the_coarse_mask_inside_their_rectangle() {
        // coarse: nothing; a patch over the right half selects its own left half (x 0.5..0.75)
        let coarse = SegMask::from_logits(4, &[-12.0; 16]);
        let side = 16;
        let l: Vec<f32> = (0..side * side).map(|i| if i % side < side / 2 { 12.0 } else { -12.0 }).collect();
        let patch = SegMask::from_logits_in(side, &l, [0.5, 0.0, 1.0, 1.0]);
        let shape = MaskShape::Object { hint: vec![Point::new(0.6, 0.5)], exclude: vec![], seg: Some(coarse), detail: vec![patch], edge: 0.0 };
        let (w, h) = (200, 100);
        let a = shape_alpha(&shape, &frame(w, h), w, h, &Rgb32f::new(w, h), &Plane::new(w, h), 0.0, None);
        assert!(a.get(20, 50) < 0.01, "outside the patch: the coarse mask");
        assert!(a.get(120, 50) > 0.99, "inside the patch, its selected half");
        assert!(a.get(190, 50) < 0.01, "inside the patch, its unselected half");
    }

    #[test]
    fn a_hostile_number_of_detail_patches_is_capped() {
        // built in memory (a deserialized document is capped already): only the first
        // MAX_DETAIL are decoded and sampled, so this needs 4 × 4 MB, not 20 000 × 4 MB
        let side = 1024;
        let l: Vec<f32> = vec![12.0; side * side];
        let patch = SegMask::from_logits_in(side, &l, [0.0, 0.0, 0.5, 1.0]);
        let shape = MaskShape::Object { hint: vec![Point::new(0.2, 0.5)], exclude: vec![], seg: None, detail: vec![patch; 20_000], edge: 0.0 };
        let (w, h) = (64, 32);
        let t = std::time::Instant::now();
        let a = shape_alpha(&shape, &frame(w, h), w, h, &Rgb32f::new(w, h), &Plane::new(w, h), 0.0, None);
        assert!(a.get(5, 16) > 0.99 && a.get(60, 16) < 0.01);
        assert!(t.elapsed() < std::time::Duration::from_secs(20), "{:?}", t.elapsed());
    }

    #[test]
    fn the_edge_setting_hardens_or_feathers_the_transition() {
        let side = 16;
        let l: Vec<f32> = (0..side * side).map(|i| ((i % side) as f32 - 7.5) * -0.6).collect(); // a gentle ramp
        let seg = SegMask::from_logits(side, &l);
        let (w, h) = (400, 40);
        let soft_px = |edge: f64| {
            let shape = MaskShape::Prompt { text: "x".into(), seg: Some(seg.clone()), detail: vec![], edge };
            let a = shape_alpha(&shape, &frame(w, h), w, h, &Rgb32f::new(w, h), &Plane::new(w, h), 0.0, None);
            assert!(a.get(2, h / 2) > 0.9 && a.get(w - 3, h / 2) < 0.1, "still the same selection at {edge}");
            (0..w).filter(|x| (0.1..0.9).contains(&a.get(*x, h / 2))).count()
        };
        let (hard, plain, soft) = (soft_px(-100.0), soft_px(0.0), soft_px(100.0));
        assert!(hard < plain && plain < soft, "transition widths {hard} < {plain} < {soft}");
    }

    #[test]
    fn ai_shapes_without_a_segmentation_select_nothing() {
        let f = frame(30, 30);
        let (img, l) = (Rgb32f::new(30, 30), Plane::new(30, 30));
        for shape in [
            MaskShape::Object { hint: vec![], exclude: vec![], seg: None, detail: vec![], edge: 0.0 },
            MaskShape::Prompt { text: "sky".into(), seg: None, detail: vec![], edge: 0.0 },
            MaskShape::Prompt { text: "sky".into(), seg: Some(SegMask { side: 4, data: "damaged!".into(), rect: None }), detail: vec![], edge: 0.0 },
        ] {
            assert!(shape_alpha(&shape, &f, 30, 30, &img, &l, 0.0, None).data.iter().all(|v| *v == 0.0));
        }
    }

    #[test]
    fn radial_inside_and_invert() {
        let f = frame(100, 100);
        let img = Rgb32f::new(100, 100);
        let l = Plane::new(100, 100);
        let shape = MaskShape::Radial { center: Point::new(0.5, 0.5), rx: 0.2, ry: 0.2, angle: 0.0, feather: 20.0, invert: false };
        let a = shape_alpha(&shape, &f, 100, 100, &img, &l, 0.0, None);
        assert!(a.get(50, 50) > 0.99 && a.get(5, 5) < 0.01);
        let m = Mask { components: vec![MaskComponent { name: None, op: MaskOp::Add, invert: true, shape }], ..Default::default() };
        let e = evaluate(&[m], &f, 100, 100, &img, &l, 0.0, None);
        assert!(e[0].alpha().get(50, 50) < 0.01);
    }

    /// Issue #517: dabs along a long segment (a fast stroke: two pointer samples far apart) are at
    /// most [`dab_spacing`] apart, painting dab by dab (the live stroke) or the whole path at once
    /// (the committed one).
    #[test]
    fn a_long_segment_gets_dabs_at_most_the_spacing_apart() {
        let r = 12.0;
        let pts = [Point::new(10.0, 20.0), Point::new(610.0, 260.0), Point::new(611.0, 260.0), Point::new(40.0, 400.0)];
        let mut live = Vec::new();
        let mut prev = None;
        for q in pts {
            if push_dabs(&mut live, prev, q, r) {
                prev = Some(q);
            }
        }
        assert!(live.len() > 3 * 600 / 12, "{} dabs", live.len());
        assert!(live.windows(2).all(|w| w[0].dist(w[1]) <= dab_spacing(r) + 1e-9));
        assert_eq!(live.first(), pts.first());
        assert_eq!(live.last(), pts.last());
        // the committed stroke places the same dabs (in output pixels; this frame maps 1:1 scaled)
        let (w, h) = (1000, 500);
        let f = frame(w, h);
        let stroke = BrushStroke { points: pts.map(|p| Point::new(p.x / w as f64, p.y / h as f64)).to_vec(), ..Default::default() };
        let committed = brush_dabs(&stroke, &f, w, h);
        let mut again = Vec::new();
        let mut prev = None;
        for p in &stroke.points {
            let q = f.norm_to_out(w, h).apply(*p);
            if push_dabs(&mut again, prev, q, committed.r) {
                prev = Some(q);
            }
        }
        assert_eq!(committed.dabs, again);
        assert!(committed.dabs.windows(2).all(|w| w[0].dist(w[1]) <= dab_spacing(committed.r) + 1e-9));
        // a hostile segment places no in-between dabs
        let mut v = Vec::new();
        assert!(!push_dabs(&mut v, Some(Point::new(f64::NAN, 0.0)), Point::new(1.0, 1.0), r));
        assert!(!push_dabs(&mut v, None, Point::new(f64::INFINITY, 1.0), r));
        push_dabs(&mut v, Some(Point::new(0.0, 0.0)), Point::new(1e300, 1.0), 0.0);
        assert!(v.len() <= 1_000_002, "{}", v.len());
    }

    /// Pen pressure scales each dab's radius and flow; a stroke without pressure data paints as before, and hostile
    /// pressures (NaN, out of range, a short list) neither panic nor paint more than full pressure.
    #[test]
    fn pen_pressure_scales_dab_size_and_flow() {
        let (w, h) = (400, 100);
        let f = frame(w, h);
        let img = Rgb32f::new(w, h);
        let l = Plane::new(w, h);
        let line = vec![Point::new(0.1, 0.5), Point::new(0.9, 0.5)];
        let alpha = |pressure: Vec<f32>| {
            let s = BrushStroke { points: line.clone(), size: 0.05, feather: 0.0, flow: 100.0, pressure, ..Default::default() };
            shape_alpha(&MaskShape::Brush { strokes: vec![s] }, &f, w, h, &img, &l, 0.0, None)
        };
        let full = alpha(vec![]);
        assert_eq!(full.data, alpha(vec![1.0, 1.0]).data, "full pressure is no pressure");
        // light at the start, full at the end: thin and faint on the left, as wide as the brush on the right
        let ramp = alpha(vec![0.1, 1.0]);
        let width = |a: &Plane, x: usize| (0..h).filter(|y| a.get(x, *y) > 0.01).count();
        assert!(width(&ramp, 60) < width(&full, 60) / 2, "{} vs {}", width(&ramp, 60), width(&full, 60));
        assert!(width(&ramp, 350) + 2 >= width(&full, 350));
        assert!(ramp.get(60, 50) < full.get(60, 50) + 1e-6);
        let faint = alpha(vec![0.2]);
        assert!(faint.data.iter().zip(&full.data).all(|(a, b)| *a <= *b + 1e-6), "never more than full pressure");
        assert!(faint.get(200, 50) > 0.0 && faint.get(200, 50) < full.get(200, 50));
        for hostile in [vec![f32::NAN, f32::INFINITY], vec![-3.0], vec![0.5; 10_000]] {
            let a = alpha(hostile);
            assert!(a.data.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
        }
        assert_eq!(pressure_radius(10.0, f32::NAN), 10.0);
        assert_eq!(pressure_radius(10.0, 0.0), 1.0);
        assert_eq!(pressure_flow(0.8, 2.0), 0.8);
    }

    #[test]
    fn brush_and_subtract() {
        let f = frame(200, 100);
        let img = Rgb32f::new(200, 100);
        let l = Plane::new(200, 100);
        let stroke = BrushStroke { points: vec![Point::new(0.1, 0.5), Point::new(0.9, 0.5)], size: 0.05, ..Default::default() };
        let erase = BrushStroke { points: vec![Point::new(0.5, 0.5)], size: 0.05, erase: true, feather: 0.0, ..Default::default() };
        let m = Mask {
            components: vec![MaskComponent { name: None, op: MaskOp::Add, invert: false, shape: MaskShape::Brush { strokes: vec![stroke, erase] } }],
            ..Default::default()
        };
        let e = evaluate(&[m], &f, 200, 100, &img, &l, 0.0, None);
        let a = &e[0].alpha();
        assert!(a.get(40, 50) > 0.9, "{}", a.get(40, 50));
        assert!(a.get(100, 50) < 0.05, "erased centre {}", a.get(100, 50));
        assert!(a.get(40, 5) < 0.01);
    }

    /// #518: holding the brush still adds no coverage. A press plus any number of stationary
    /// pointer samples paints exactly the single dab of the press, whatever the frame rate.
    #[test]
    fn holding_the_brush_still_adds_no_coverage() {
        let (w, h) = (200, 100);
        let f = frame(w, h);
        let img = Rgb32f::new(w, h);
        let l = Plane::new(w, h);
        let p = Point::new(0.5, 0.5);
        let spot = |samples: usize, flow: f64| {
            let s = BrushStroke { points: vec![p; samples], size: 0.1, feather: 80.0, flow, ..Default::default() };
            shape_alpha(&MaskShape::Brush { strokes: vec![s] }, &f, w, h, &img, &l, 0.0, None)
        };
        for flow in [100.0, 40.0] {
            let press = spot(1, flow);
            // the feathered edge is soft to begin with
            let edge = press.get(100 + 14, 50);
            assert!(edge > 0.05 && edge < 0.6, "flow {flow}: edge {edge}");
            for n in [2, 5, 60, 600] {
                let held = spot(n, flow);
                assert!(held.data == press.data, "flow {flow}: {n} stationary samples hardened the edge {edge} → {}", held.get(100 + 14, 50));
            }
        }
        let s = BrushStroke { points: vec![p; 60], size: 0.1, ..Default::default() };
        assert_eq!(brush_dabs(&s, &f, w, h).dabs.len(), 1, "one dab for the press");
        // a stroke that pauses partway lays the same dabs as one that doesn't
        let (a, b) = (Point::new(0.2, 0.5), Point::new(0.8, 0.5));
        let paused = BrushStroke { points: vec![a, p, p, p, p, b], flow: 30.0, ..Default::default() };
        let smooth = BrushStroke { points: vec![a, p, b], flow: 30.0, ..Default::default() };
        assert_eq!(brush_dabs(&paused, &f, w, h).dabs, brush_dabs(&smooth, &f, w, h).dabs);
    }

    /// Flow builds up by passes: going back over an area in the same stroke adds coverage.
    #[test]
    fn a_second_pass_builds_up_with_low_flow() {
        let (w, h) = (200, 100);
        let f = frame(w, h);
        let img = Rgb32f::new(w, h);
        let l = Plane::new(w, h);
        let (a, b) = (Point::new(0.2, 0.5), Point::new(0.8, 0.5));
        let paint = |points: Vec<Point>| {
            let s = BrushStroke { points, size: 0.05, feather: 50.0, flow: 20.0, ..Default::default() };
            shape_alpha(&MaskShape::Brush { strokes: vec![s] }, &f, w, h, &img, &l, 0.0, None)
        };
        let once = paint(vec![a, b]);
        let twice = paint(vec![a, b, a]);
        let thrice = paint(vec![a, b, a, b]);
        let (o, t, th) = (once.get(100, 50), twice.get(100, 50), thrice.get(100, 50));
        assert!(o > 0.05 && o < 0.99, "one pass {o}");
        assert!(t > o + 0.02 && th > t + 0.01, "passes build up: {o} → {t} → {th}");
    }

    #[test]
    fn auto_mask_stops_at_edges() {
        // dark left half, bright right half; a stroke along the boundary, centred on the dark side
        let (w, h) = (200, 100);
        let f = frame(w, h);
        let img = Rgb32f::from_fn(w, h, |x, _| if x < 100 { [0.03; 3] } else { [0.6, 0.5, 0.4] });
        let l = img.map(crate::local::log_lum);
        let stroke = |auto_mask| BrushStroke {
            points: vec![Point::new(0.47, 0.2), Point::new(0.47, 0.8)],
            size: 0.08,
            feather: 0.0,
            auto_mask,
            ..Default::default()
        };
        let comp = |auto| MaskShape::Brush { strokes: vec![stroke(auto)] };
        let plain = shape_alpha(&comp(false), &f, w, h, &img, &l, 0.0, None);
        let auto = shape_alpha(&comp(true), &f, w, h, &img, &l, 0.0, None);
        // without Auto Mask the brush spills over the edge; with it, it stays on the dark side
        assert!(plain.get(105, 50) > 0.9, "{}", plain.get(105, 50));
        assert!(auto.get(105, 50) < 0.05, "spill {}", auto.get(105, 50));
        assert!(auto.get(110, 50) < 0.02);
        assert!(auto.get(90, 50) > 0.9, "painted side {}", auto.get(90, 50));
        assert!(auto.get(99, 50) > 0.8, "up to the edge {}", auto.get(99, 50));
        // on a flat area Auto Mask paints like the plain brush
        let flat = Rgb32f::from_fn(w, h, |_, _| [0.2; 3]);
        let fl = flat.map(crate::local::log_lum);
        let a = shape_alpha(&comp(true), &f, w, h, &flat, &fl, 0.0, None);
        let b = shape_alpha(&comp(false), &f, w, h, &flat, &fl, 0.0, None);
        assert!((a.get(94, 50) - b.get(94, 50)).abs() < 0.02, "{} vs {}", a.get(94, 50), b.get(94, 50));
    }

    /// Refine Edges: a soft mask over a hard edge in the photo snaps to that edge.
    #[test]
    fn refine_edges_follows_the_photo() {
        let (w, h) = (120usize, 80usize);
        // left half dark, right half bright
        let img = Rgb32f::from_fn(w, h, |x, _| if x < 60 { [0.05; 3] } else { [0.6; 3] });
        let log_l = Plane::from_fn(w, h, |x, _| if x < 60 { (0.05f32).log2() } else { (0.6f32).log2() });
        let f = Frame::new(w, h, &Default::default(), true);
        let soft = Mask {
            components: vec![MaskComponent {
                name: None,
                op: MaskOp::Add,
                invert: false,
                shape: MaskShape::Linear { start: Point::new(0.75, 0.5), end: Point::new(0.25, 0.5) },
            }],
            ..Default::default()
        };
        let refined = Mask { refine: 100.0, ..soft.clone() };
        let step = |m: &Mask| {
            let a = evaluate_one(m, &f, w, h, &img, &log_l, 0.0, None);
            a.data[40 * w + 63] - a.data[40 * w + 56]
        };
        let (plain, sharp) = (step(&soft), step(&refined));
        assert!(sharp > plain * 1.5 && sharp > 0.1, "the edge in the mask follows the photo's: {plain} → {sharp}");
    }

    /// Issue #157: a colour-range sample of one flat patch must not select a clearly different
    /// patch. The two patches are the ones from the report (sRGB 120,150,155 and 200,198,195),
    /// sampled the way `mask.sampleColor` does (3×3 mean of the selection-space OkLab).
    #[test]
    fn color_range_keeps_to_the_sampled_colour() {
        use lightcraft_color::{REC2020, SRGB, transfer::decode_srgb8};
        let (w, h) = (120usize, 40usize);
        let m = SRGB.to_space(&REC2020);
        let patch = |rgb: [u8; 3]| m.apply_f32(rgb.map(decode_srgb8));
        let (left, right) = (patch([120, 150, 155]), patch([200, 198, 195]));
        let img = Rgb32f::from_fn(w, h, |x, _| if x < 60 { left } else { right });
        let log_l = img.map(crate::local::log_lum);
        let f = Frame::new(w, h, &Default::default(), true);
        let mut sample = [0f64; 3];
        for y in 19..=21 {
            for x in 29..=31 {
                let lab = lightcraft_color::perceptual::oklab_from_2020(tonemap_for_select(img.data[y * w + x]));
                for k in 0..3 {
                    sample[k] += lab[k] as f64 / 9.0;
                }
            }
        }
        let alpha = |refine| {
            let shape = MaskShape::ColorRange { samples: vec![sample], refine };
            let a = shape_alpha(&shape, &f, w, h, &img, &log_l, 0.0, None);
            (a.get(30, 20), a.get(90, 20))
        };
        for refine in [0.0, 50.0, 85.0] {
            let (l, r) = alpha(refine);
            assert!(l > 0.95, "refine {refine}: sampled patch {l}");
            assert!(r < 0.05, "refine {refine}: other patch {r}");
        }
        // Refine 100 reaches furthest (the grey is ~0.063 away, the fade ends at 0.075), but the
        // other patch stays mostly out
        let (l, r) = alpha(100.0);
        assert!(l > 0.95 && r < 0.3, "refine 100: {l} vs {r}");
    }

    /// A half-resolution matte selecting the left `frac` of a `w × h` source.
    fn left_matte(w: usize, h: usize, frac: f64) -> Image<u8> {
        Image::from_fn(w / 2, h / 2, |x, _| if (x as f64 + 0.5) < frac * (w / 2) as f64 { 255 } else { 0 })
    }

    /// The Sky mask follows the source's sky matte where it has one (here: the bottom-left of a
    /// uniformly bright blue photo, where the heuristic sees no sky, and not its top right, where
    /// it does), through user orientation, at any output size; without one it keeps the heuristic.
    #[test]
    fn sky_uses_the_sources_matte() {
        let (w, h) = (200, 100);
        let img = Rgb32f::filled(w, h, [0.5, 0.7, 1.4]);
        let l = img.map(crate::local::log_lum);
        let mut mattes = Mattes::default();
        mattes.push(MatteKind::Sky, left_matte(w, h, 0.5));
        let f = frame(w, h);
        let heuristic = shape_alpha(&MaskShape::Sky, &f, w, h, &img, &l, 0.0, None);
        let matte = shape_alpha(&MaskShape::Sky, &f, w, h, &img, &l, 0.0, Some(&mattes));
        assert!(heuristic.get(150, 5) > 0.9 && heuristic.get(25, 90) < 0.1, "{} {}", heuristic.get(150, 5), heuristic.get(25, 90));
        assert!(matte.get(150, 5) < 0.01 && matte.get(25, 90) > 0.99, "{} {}", matte.get(150, 5), matte.get(25, 90));
        // mattes of other kinds leave the heuristic alone
        let mut hair = Mattes::default();
        hair.push(MatteKind::Hair, left_matte(w, h, 0.5));
        assert_eq!(shape_alpha(&MaskShape::Sky, &f, w, h, &img, &l, 0.0, Some(&hair)), heuristic);
        // rotated 90° clockwise, the source's left half is the top half; a preview and a larger
        // render agree
        let s = lightcraft_develop::DevelopSettings { orientation: Orientation::Rotate90, ..Default::default() };
        let f = Frame::new(w, h, &s, true);
        for (ow, oh) in [(100, 200), (25, 50)] {
            let small = Rgb32f::filled(ow, oh, [0.5, 0.7, 1.4]);
            let a = shape_alpha(&MaskShape::Sky, &f, ow, oh, &small, &small.map(crate::local::log_lum), 0.0, Some(&mattes));
            let at = |x: f64, y: f64| a.get((x * ow as f64) as usize, (y * oh as f64) as usize);
            assert!(at(0.5, 0.2) > 0.99 && at(0.5, 0.8) < 0.01, "{ow}×{oh}: {} {}", at(0.5, 0.2), at(0.5, 0.8));
        }
    }

    /// Subject, Background and People use person mattes: the whole person is the union of the
    /// parts; a People part without a matte keeps the heuristic.
    #[test]
    fn people_and_subject_use_person_mattes() {
        let (w, h) = (200, 100);
        let img = Rgb32f::filled(w, h, [0.2; 3]);
        let l = img.map(crate::local::log_lum);
        let mut mattes = Mattes::default();
        mattes.push(MatteKind::Skin, left_matte(w, h, 0.25));
        let right: Image<u8> = Image::from_fn(w / 2, h / 2, |x, _| if x >= 75 { 255 } else { 0 });
        mattes.push(MatteKind::Hair, right);
        let f = frame(w, h);
        let eval = |shape: &MaskShape| shape_alpha(shape, &f, w, h, &img, &l, 0.0, Some(&mattes));
        let subject = eval(&MaskShape::Subject);
        assert!(subject.get(10, 50) > 0.99 && subject.get(190, 50) > 0.99 && subject.get(100, 50) < 0.01);
        let background = eval(&MaskShape::Background);
        assert!(background.get(100, 50) > 0.99 && background.get(10, 50) < 0.01);
        let hair = eval(&MaskShape::People { person: 0, parts: vec!["Hair".into()] });
        assert!(hair.get(190, 50) > 0.99 && hair.get(10, 50) < 0.01);
        let lips = MaskShape::People { person: 0, parts: vec!["Lips".into()] };
        assert_eq!(eval(&lips), shape_alpha(&lips, &f, w, h, &img, &l, 0.0, None));
    }
}
