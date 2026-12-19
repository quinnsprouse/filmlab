use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use crate::grain::pcg;
use crate::texture::{Region, Size};

use super::meter::SemanticSamples;
use super::{Darkroom, SceneSemantics, SemanticKind};

fn area_weights(i: usize, source: usize, target: usize) -> impl Iterator<Item = (usize, f32)> {
    let start = i * source;
    let end = start + source;
    let norm = 1.0 / source as f32;
    (start / target..end.div_ceil(target)).map(move |pixel| {
        let left = pixel * target;
        let coverage = (left + target).min(end) - left.max(start);
        (pixel, coverage as f32 * norm)
    })
}

pub(super) fn resize_area<const N: usize>(
    src: &[[f32; N]],
    from: Size,
    to: Size,
    sample: impl Fn([f32; N]) -> [f32; N] + Sync,
) -> Vec<[f32; N]> {
    let mut out = vec![[0.0; N]; to.w * to.h];
    out.par_chunks_mut(to.w.max(1)).enumerate().for_each(|(j, row)| {
        for (y, wy) in area_weights(j, from.h, to.h) {
            let source = &src[y * from.w..][..from.w];
            for (i, dst) in row.iter_mut().enumerate() {
                for (x, wx) in area_weights(i, from.w, to.w) {
                    let weight = wx * wy;
                    for (d, value) in dst.iter_mut().zip(sample(source[x])) {
                        *d += value * weight;
                    }
                }
            }
        }
    });
    out
}

const SAMPLE_BUDGET: usize = 40_000;

#[derive(Clone, Copy)]
pub(crate) struct MeterGrid {
    region: Region,
    pub cols: usize,
    pub rows: usize,
}

impl MeterGrid {
    pub fn new(region: Region) -> Self {
        let Region { w, h, .. } = region;
        if w * h <= SAMPLE_BUDGET {
            return Self { region, cols: w, rows: h };
        }
        let short = (SAMPLE_BUDGET as f64 * w.min(h) as f64 / w.max(h) as f64).sqrt().round() as usize;
        let short = short.clamp(1, w.min(h));
        let long = (SAMPLE_BUDGET / short).min(w.max(h));
        let (cols, rows) = if w >= h { (long, short) } else { (short, long) };
        Self { region, cols, rows }
    }

    pub fn len(self) -> usize {
        self.cols * self.rows
    }

    fn pixel(self, k: usize) -> (usize, usize) {
        let jitter = pcg(k as u32) as usize;
        let x = ((k % self.cols) * self.region.w + (((jitter & 0xffff) * self.region.w) >> 16)) / self.cols;
        let y = ((k / self.cols) * self.region.h + (((jitter >> 16) * self.region.h) >> 16)) / self.rows;
        (x, y)
    }

    pub fn indices(self) -> impl Iterator<Item = usize> {
        (0..self.len()).map(move |k| {
            let (x, y) = self.pixel(k);
            y * self.region.w + x
        })
    }
}

#[derive(PartialEq)]
struct ScanKey {
    region: Region,
    frame: Size,
    depth: Option<(u64, u32)>,
    semantics: Option<(u64, [u64; 6])>,
}

pub(super) struct ScanWeights {
    pub depth: Vec<f64>,
    pub semantics: Option<SemanticSamples>,
}

static CACHE: Mutex<VecDeque<(ScanKey, Arc<ScanWeights>)>> = Mutex::new(VecDeque::new());

pub fn clear_scan_cache() {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

impl ScanWeights {
    pub fn cached(dark: &Darkroom, grid: MeterGrid, frame: Size) -> Arc<Self> {
        let strength = dark.request.depth_sculpt;
        let depth = dark.depth.as_ref().filter(|_| strength > 0.0);
        let semantics = dark.semantics.as_ref().filter(|s| !s.is_empty());
        let key = ScanKey {
            region: grid.region,
            frame,
            depth: depth.map(|d| (d.id, strength.to_bits())),
            semantics: semantics.map(|s| (s.id, dark.sem_frame_to_norm.map(f64::to_bits))),
        };
        if let Some((_, hit)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == key) {
            return hit.clone();
        }
        let inv_w = 1.0 / frame.w.saturating_sub(1).max(1) as f64;
        let inv_h = 1.0 / frame.h.saturating_sub(1).max(1) as f64;
        let point = |k| {
            let (x, y) = grid.pixel(k);
            ((grid.region.x + x) as f64 * inv_w, (grid.region.y + y) as f64 * inv_h)
        };
        let depth = match depth {
            Some(field) => (0..grid.len())
                .into_par_iter()
                .map(|k| {
                    let (u, v) = point(k);
                    f64::from(1.0 + strength * (field.sample_weight(u as f32, v as f32) - 1.0))
                })
                .collect(),
            None => vec![1.0; grid.len()],
        };
        let semantics = semantics.map(|s| sample_semantics(s, dark.sem_frame_to_norm, grid.len(), point));
        let weights = Arc::new(Self { depth, semantics });
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() == 4 {
            cache.pop_front();
        }
        cache.push_back((key, weights.clone()));
        weights
    }
}

fn sample_semantics(
    scene: &SceneSemantics,
    [a, b, tx, c, d, ty]: [f64; 6],
    count: usize,
    point: impl Fn(usize) -> (f64, f64) + Sync,
) -> SemanticSamples {
    let mut face = vec![0.0; count];
    let mut skin = vec![0.0; count];
    let mut subject = vec![0.0; count];
    let mut sky = vec![0.0; count];
    let mut foliage = vec![0.0; count];
    let mut tile = vec![0; count];
    (&mut face, &mut skin, &mut subject, &mut sky, &mut foliage, &mut tile)
        .into_par_iter()
        .enumerate()
        .for_each(|(k, (face, skin, subject, sky, foliage, tile))| {
            let (u, v) = point(k);
            let x = (a * u + b * v + tx).clamp(0.0, 1.0) as f32;
            let y = (c * u + d * v + ty).clamp(0.0, 1.0) as f32;
            *face = scene.sample_face_core(x, y);
            *skin = scene.sample(SemanticKind::Skin, x, y);
            *subject = scene.sample_subject(x, y);
            *sky = scene.sample(SemanticKind::Sky, x, y);
            *foliage = scene.sample(SemanticKind::Foliage, x, y);
            *tile = SemanticSamples::tile_at(u, v);
        });
    SemanticSamples { face, skin, subject, sky, foliage, tile }
}
