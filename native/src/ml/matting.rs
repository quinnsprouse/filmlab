use std::path::PathBuf;

use lightcraft_develop::SegMask;
use lightcraft_develop::segmask::MAX_DETAIL;

use super::{ComputeUnits, rect_iou, rgb_to_nchw, sample_rgb};
use crate::model_queue::{Priority, lock_for_neural_engine};

pub const MODEL_FILE: &str = "vitmatte_s.mlmodelc";
pub const TILE: usize = 512;
const INPUT_NAME: &str = "image_and_trimap";
const OUTPUT_NAME: &str = "alpha";
const SURE_LOGIT: f32 = 2.5;
const BAND_REFERENCE_SIDE: f64 = 288.0;
const MIN_UNKNOWN_CELLS: usize = 24;
const MAX_TILE_IOU: f64 = 0.35;
const ALPHA_EPS: f64 = 1e-4;
const UNKNOWN: f32 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrimapBand {
    Tight,
    Medium,
    Hair,
}

impl TrimapBand {
    fn cells(self) -> usize {
        match self {
            TrimapBand::Tight => 2,
            TrimapBand::Medium => 4,
            TrimapBand::Hair => 7,
        }
    }

    fn radius_on(self, side: usize) -> usize {
        ((self.cells() as f64 * side as f64 / BAND_REFERENCE_SIDE).round() as usize).max(1)
    }
}

fn model_path() -> Option<PathBuf> {
    super::matting_model(MODEL_FILE)
}

pub fn available() -> bool {
    model_path().is_some()
}

pub fn refine_logits_with_vitmatte(
    rgb: &[u8],
    w: usize,
    h: usize,
    coarse_logits: &[f32],
    side: usize,
    band: TrimapBand,
) -> Result<Option<Vec<SegMask>>, String> {
    let Some(path) = model_path() else { return Ok(None) };
    if w == 0 || h == 0 || rgb.len() != w * h * 3 {
        return Err(format!("ViTMatte needs {w}x{h} RGB, got {} bytes", rgb.len()));
    }
    if side == 0 || coarse_logits.len() < side * side {
        return Err(format!("coarse logits hold {} values, side {side} needs {}", coarse_logits.len(), side * side));
    }
    let trimap = build_trimap(coarse_logits, side, band);
    let tiles = plan_tiles(&trimap, side, w, h);
    if tiles.is_empty() {
        return Ok(None);
    }
    let session = super::session_on(&path, ComputeUnits::CpuAndNeuralEngine)?;
    let _lane = lock_for_neural_engine(Priority::EdgeMatte, None).ok_or("ViTMatte cancelled")?;
    let mut masks = Vec::with_capacity(tiles.len());
    for rect in tiles {
        let (input, tile_trimap) = tile_input(rgb, w, h, &trimap, side, rect);
        let mut alpha = session.predict_f32(INPUT_NAME, &[1, 4, TILE, TILE], &input, OUTPUT_NAME)?;
        if alpha.len() != TILE * TILE {
            return Err(format!("ViTMatte returned {} alpha values, expected {}", alpha.len(), TILE * TILE));
        }
        keep_known(&mut alpha, &tile_trimap);
        let logits: Vec<f32> = alpha.iter().map(|&a| alpha_to_logit(a)).collect();
        masks.push(SegMask::from_logits_in(TILE, &logits, rect));
    }
    Ok(Some(masks))
}

pub fn alpha_to_logit(alpha: f32) -> f32 {
    let a = if alpha.is_finite() { f64::from(alpha).clamp(ALPHA_EPS, 1.0 - ALPHA_EPS) } else { 0.5 };
    (a / (1.0 - a)).ln() as f32
}

fn keep_known(alpha: &mut [f32], trimap: &[f32]) {
    for (a, &t) in alpha.iter_mut().zip(trimap) {
        if t != UNKNOWN {
            *a = t;
        }
    }
}

pub fn build_trimap(logits: &[f32], side: usize, band: TrimapBand) -> Vec<f32> {
    let n = side * side;
    let radius = band.radius_on(side);
    let fg: Vec<bool> = logits[..n].iter().map(|&l| l > SURE_LOGIT).collect();
    let bg: Vec<bool> = logits[..n].iter().map(|&l| l < -SURE_LOGIT).collect();
    let fg = erode(&fg, side, radius);
    let bg = erode(&bg, side, radius);
    fg.iter()
        .zip(&bg)
        .map(|(&f, &b)| {
            if f {
                1.0
            } else if b {
                0.0
            } else {
                UNKNOWN
            }
        })
        .collect()
}

fn erode_line(line: &[bool], radius: usize) -> Vec<bool> {
    let n = line.len();
    let mut misses = vec![0usize; n + 1];
    for (i, &v) in line.iter().enumerate() {
        misses[i + 1] = misses[i] + usize::from(!v);
    }
    (0..n)
        .map(|i| {
            let lo = i.saturating_sub(radius);
            let hi = (i + radius + 1).min(n);
            misses[hi] == misses[lo]
        })
        .collect()
}

fn erode(mask: &[bool], side: usize, radius: usize) -> Vec<bool> {
    let mut rows = vec![false; side * side];
    for y in 0..side {
        let eroded = erode_line(&mask[y * side..(y + 1) * side], radius);
        rows[y * side..(y + 1) * side].copy_from_slice(&eroded);
    }
    let mut out = vec![false; side * side];
    let mut column = vec![false; side];
    for x in 0..side {
        for (y, c) in column.iter_mut().enumerate() {
            *c = rows[y * side + x];
        }
        for (y, v) in erode_line(&column, radius).into_iter().enumerate() {
            out[y * side + x] = v;
        }
    }
    out
}

fn tile_span(px: usize) -> f64 {
    TILE.min(px) as f64 / px.max(1) as f64
}

pub fn plan_tiles(trimap: &[f32], side: usize, w: usize, h: usize) -> Vec<[f64; 4]> {
    if side == 0 || trimap.len() < side * side || w == 0 || h == 0 {
        return Vec::new();
    }
    let (span_x, span_y) = (tile_span(w), tile_span(h));
    let cw = ((span_x * side as f64).round() as usize).clamp(1, side);
    let ch = ((span_y * side as f64).round() as usize).clamp(1, side);
    let stride = (cw.min(ch) / 4).max(1);
    let mut integral = vec![0usize; (side + 1) * (side + 1)];
    for y in 0..side {
        for x in 0..side {
            let unknown = usize::from(trimap[y * side + x] == UNKNOWN);
            integral[(y + 1) * (side + 1) + x + 1] = unknown + integral[y * (side + 1) + x + 1] + integral[(y + 1) * (side + 1) + x] - integral[y * (side + 1) + x];
        }
    }
    let window = |x0: usize, y0: usize| {
        let (x1, y1) = (x0 + cw, y0 + ch);
        integral[y1 * (side + 1) + x1] + integral[y0 * (side + 1) + x0] - integral[y0 * (side + 1) + x1] - integral[y1 * (side + 1) + x0]
    };
    let starts = |len: usize| {
        let last = side - len;
        let mut v: Vec<usize> = (0..=last).step_by(stride).collect();
        if v.last() != Some(&last) {
            v.push(last);
        }
        v
    };
    let mut candidates: Vec<(usize, [f64; 4])> = Vec::new();
    for &y0 in &starts(ch) {
        for &x0 in &starts(cw) {
            let count = window(x0, y0);
            if count < MIN_UNKNOWN_CELLS {
                continue;
            }
            let cx = (x0 as f64 + cw as f64 * 0.5) / side as f64;
            let cy = (y0 as f64 + ch as f64 * 0.5) / side as f64;
            candidates.push((count, centered_rect(cx, cy, span_x, span_y)));
        }
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
    let mut tiles: Vec<[f64; 4]> = Vec::new();
    for (_, rect) in candidates {
        if tiles.iter().all(|t| rect_iou(*t, rect) <= MAX_TILE_IOU) {
            tiles.push(rect);
            if tiles.len() >= MAX_DETAIL {
                break;
            }
        }
    }
    tiles
}

fn centered_rect(cx: f64, cy: f64, span_x: f64, span_y: f64) -> [f64; 4] {
    let x0 = (cx - span_x * 0.5).clamp(0.0, (1.0 - span_x).max(0.0));
    let y0 = (cy - span_y * 0.5).clamp(0.0, (1.0 - span_y).max(0.0));
    [x0, y0, (x0 + span_x).min(1.0), (y0 + span_y).min(1.0)]
}

fn tile_input(rgb: &[u8], w: usize, h: usize, trimap: &[f32], side: usize, rect: [f64; 4]) -> (Vec<f32>, Vec<f32>) {
    let crop = sample_rgb(rgb, w, h, rect, TILE);
    let mut input = rgb_to_nchw(&crop, TILE, 4);
    let plane = TILE * TILE;
    let tile_trimap = sample_trimap(trimap, side, rect);
    input[3 * plane..].copy_from_slice(&tile_trimap);
    (input, tile_trimap)
}

fn sample_trimap(trimap: &[f32], side: usize, rect: [f64; 4]) -> Vec<f32> {
    let cell = |norm: f64| ((norm * side as f64).floor().max(0.0) as usize).min(side - 1);
    let cols: Vec<usize> = (0..TILE).map(|i| cell(rect[0] + (i as f64 + 0.5) / TILE as f64 * (rect[2] - rect[0]))).collect();
    let mut out = vec![UNKNOWN; TILE * TILE];
    for j in 0..TILE {
        let gy = cell(rect[1] + (j as f64 + 0.5) / TILE as f64 * (rect[3] - rect[1]));
        for (i, &gx) in cols.iter().enumerate() {
            out[j * TILE + i] = trimap[gy * side + gx];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIDE: usize = 288;

    fn disc_logits(cx: f64, cy: f64, r: f64) -> Vec<f32> {
        let mut out = vec![0.0f32; SIDE * SIDE];
        for y in 0..SIDE {
            for x in 0..SIDE {
                let u = (x as f64 + 0.5) / SIDE as f64;
                let v = (y as f64 + 0.5) / SIDE as f64;
                let d = (u - cx).hypot(v - cy);
                out[y * SIDE + x] = ((r - d) * 400.0) as f32;
            }
        }
        out
    }

    fn at(map: &[f32], u: f64, v: f64) -> f32 {
        let x = ((u * SIDE as f64) as usize).min(SIDE - 1);
        let y = ((v * SIDE as f64) as usize).min(SIDE - 1);
        map[y * SIDE + x]
    }

    fn unknown_count(map: &[f32]) -> usize {
        map.iter().filter(|&&t| t == UNKNOWN).count()
    }

    #[test]
    fn trimap_marks_core_background_and_band() {
        let logits = disc_logits(0.5, 0.5, 0.3);
        let trimap = build_trimap(&logits, SIDE, TrimapBand::Medium);
        assert_eq!(at(&trimap, 0.5, 0.5), 1.0);
        assert_eq!(at(&trimap, 0.02, 0.02), 0.0);
        assert_eq!(at(&trimap, 0.8, 0.5), UNKNOWN);
        assert!(trimap.iter().all(|&t| t == 0.0 || t == UNKNOWN || t == 1.0));
    }

    #[test]
    fn wider_band_leaves_more_unknown() {
        let logits = disc_logits(0.5, 0.5, 0.3);
        let tight = unknown_count(&build_trimap(&logits, SIDE, TrimapBand::Tight));
        let medium = unknown_count(&build_trimap(&logits, SIDE, TrimapBand::Medium));
        let hair = unknown_count(&build_trimap(&logits, SIDE, TrimapBand::Hair));
        assert!(tight < medium && medium < hair, "{tight} {medium} {hair}");
    }

    #[test]
    fn band_radius_scales_with_grid() {
        assert_eq!(TrimapBand::Hair.radius_on(288), 7);
        assert_eq!(TrimapBand::Tight.radius_on(576), 4);
        assert_eq!(TrimapBand::Tight.radius_on(64), 1);
    }

    #[test]
    fn tiles_cover_the_boundary_without_overlap() {
        let trimap = build_trimap(&disc_logits(0.5, 0.5, 0.3), SIDE, TrimapBand::Hair);
        let tiles = plan_tiles(&trimap, SIDE, 2048, 3072);
        assert!(!tiles.is_empty() && tiles.len() <= MAX_DETAIL);
        for (i, t) in tiles.iter().enumerate() {
            assert!((t[2] - t[0] - 0.25).abs() < 1e-9);
            assert!((t[3] - t[1] - 512.0 / 3072.0).abs() < 1e-9);
            assert!(t.iter().all(|v| (0.0..=1.0).contains(v)));
            let cx = 0.5 * (t[0] + t[2]);
            let cy = 0.5 * (t[1] + t[3]);
            let d = (cx - 0.5).hypot(cy - 0.5);
            assert!(d > 0.1 && d < 0.5, "tile {t:?} misses the edge");
            for other in &tiles[i + 1..] {
                assert!(rect_iou(*t, *other) <= MAX_TILE_IOU);
            }
        }
    }

    #[test]
    fn no_tiles_without_unknown_pixels() {
        let trimap = vec![1.0f32; SIDE * SIDE];
        assert!(plan_tiles(&trimap, SIDE, 4000, 6000).is_empty());
    }

    #[test]
    fn small_photo_uses_one_whole_frame_tile() {
        let trimap = build_trimap(&disc_logits(0.5, 0.5, 0.3), SIDE, TrimapBand::Medium);
        let tiles = plan_tiles(&trimap, SIDE, 400, 300);
        assert_eq!(tiles, vec![[0.0, 0.0, 1.0, 1.0]]);
    }

    #[test]
    fn alpha_round_trips_through_logits() {
        for a in [0.001f32, 0.2, 0.5, 0.9, 0.999] {
            let l = alpha_to_logit(a);
            let back = 1.0 / (1.0 + (-l).exp());
            assert!((back - a).abs() < 1e-4, "{a} -> {l} -> {back}");
        }
        let hi = alpha_to_logit(1.0);
        assert!((hi - 9.21).abs() < 0.01 && hi.is_finite());
        assert!((alpha_to_logit(0.0) + hi).abs() < 1e-4);
        assert_eq!(alpha_to_logit(f32::NAN), 0.0);
    }

    #[test]
    fn tile_input_carries_trimap_and_known_regions_stay_fixed() {
        let (w, h) = (64usize, 64usize);
        let rgb = vec![255u8; w * h * 3];
        let trimap = build_trimap(&disc_logits(0.5, 0.5, 0.3), SIDE, TrimapBand::Medium);
        let rect = [0.0, 0.0, 1.0, 1.0];
        let (input, tile_trimap) = tile_input(&rgb, w, h, &trimap, SIDE, rect);
        let plane = TILE * TILE;
        assert_eq!(input.len(), 4 * plane);
        assert!(input[..3 * plane].iter().all(|&v| v == 1.0));
        assert_eq!(&input[3 * plane..], &tile_trimap[..]);
        assert_eq!(tile_trimap[(TILE / 2) * TILE + TILE / 2], 1.0);
        assert_eq!(tile_trimap[0], 0.0);
        let mut alpha = vec![0.3f32; plane];
        keep_known(&mut alpha, &tile_trimap);
        assert_eq!(alpha[0], 0.0);
        assert_eq!(alpha[(TILE / 2) * TILE + TILE / 2], 1.0);
        let seg = SegMask::from_logits_in(TILE, &alpha.iter().map(|&a| alpha_to_logit(a)).collect::<Vec<_>>(), rect);
        assert_eq!(seg.side as usize, TILE);
        assert_eq!(seg.logits().map(|l| l.len()), Some(plane));
    }

    #[test]
    fn installed_vitmatte_finds_the_edge_it_is_given_on_the_neural_engine() {
        if !available() {
            return;
        }
        let (w, h) = (640usize, 480usize);
        let rgb: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (u, v) = (((i % w) as f64 + 0.5) / w as f64, ((i / w) as f64 + 0.5) / h as f64);
                if (u - 0.5).hypot(v - 0.5) < 0.3 { [230, 200, 180] } else { [20, 40, 90] }
            })
            .collect();
        let tiles = refine_logits_with_vitmatte(&rgb, w, h, &disc_logits(0.5, 0.5, 0.3), SIDE, TrimapBand::Hair)
            .expect("ViTMatte runs")
            .expect("the disc edge needs tiles");
        let edge = tiles.iter().find(|t| t.bounds().is_some_and(|b| b[0] < 0.45 && b[2] > 0.55 && b[1] < 0.15 && b[3] > 0.25)).expect("a tile on the top edge");
        let (logits, bounds) = (edge.logits().unwrap_or_default(), edge.bounds().unwrap_or(crate::masks::segment::WHOLE));
        let inside = crate::masks::segment::sample_logits(&logits, TILE, bounds, 0.5, 0.215);
        let outside = crate::masks::segment::sample_logits(&logits, TILE, bounds, 0.5, 0.185);
        assert!(inside > 2.0 && outside < -2.0, "inside {inside} outside {outside}");
    }

    #[test]
    fn missing_model_returns_none() {
        if available() {
            return;
        }
        let logits = disc_logits(0.5, 0.5, 0.3);
        let rgb = vec![0u8; 32 * 32 * 3];
        assert_eq!(refine_logits_with_vitmatte(&rgb, 32, 32, &logits, SIDE, TrimapBand::Hair), Ok(None));
    }
}
