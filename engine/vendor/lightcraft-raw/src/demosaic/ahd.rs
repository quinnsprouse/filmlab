//! Adaptive Homogeneity-Directed demosaicing (K. Hirakawa, T. W. Parks, "Adaptive homogeneity-directed
//! demosaicing algorithm", IEEE Trans. Image Processing 14(3), 2005), implemented from the paper:
//!
//! 1. Interpolate green horizontally and vertically (5-tap filter [−¼ ½ ½ ½ −¼] across the missing site,
//!    clamped to the two adjacent greens), giving two candidate green planes.
//! 2. Complete each candidate with red/blue by colour-difference (C − G) interpolation.
//! 3. Convert both candidates to CIELab and measure, per pixel, how many of its 4 neighbours lie within the
//!    adaptive luminance / chrominance tolerances (ε_L, ε_C from the paper) — the homogeneity.
//! 4. Sum homogeneity over a 3×3 window and pick the more homogeneous candidate (average on ties).
//!
//! Work is done in overlapping tiles (bounded memory), every tile in parallel and written
//! straight into the output. Each step runs only where the tile's output depends on it: the choice reads the
//! homogeneity 1 pixel around the tile, which reads Lab 2 pixels around, the candidates read the greens 3
//! pixels around, and those read the mosaic 5 pixels around, inside the `MARGIN`.

use super::{Mosaic, Samples};
use crate::{Rect, Rgb32f};
use rayon::prelude::*;

const TILE: usize = 128;
const MARGIN: usize = 6;

#[derive(Default)]
struct TileScratch {
    mos: Vec<f32>,
    col: Vec<u8>,
    gh: Vec<f32>,
    gv: Vec<f32>,
    rh: Vec<[f32; 3]>,
    lh: Vec<[f32; 3]>,
    rv: Vec<[f32; 3]>,
    lv: Vec<[f32; 3]>,
    hh: Vec<u8>,
    hv: Vec<u8>,
    hh_h: Vec<u8>,
    hv_h: Vec<u8>,
}

impl TileScratch {
    fn ensure(&mut self, n: usize) {
        if self.mos.len() < n {
            self.mos.resize(n, 0.0);
            self.col.resize(n, 0);
            self.gh.resize(n, 0.0);
            self.gv.resize(n, 0.0);
            self.rh.resize(n, [0.0; 3]);
            self.lh.resize(n, [0.0; 3]);
            self.rv.resize(n, [0.0; 3]);
            self.lv.resize(n, [0.0; 3]);
            self.hh.resize(n, 0);
            self.hv.resize(n, 0);
            self.hh_h.resize(n, 0);
            self.hv_h.resize(n, 0);
        }
    }
}

pub(crate) fn ahd(m: &Mosaic) -> Rgb32f {
    ahd_region(m, Rect::new(0, 0, m.w, m.h))
}

pub(crate) fn ahd_region<S: Samples>(m: &S, r: Rect) -> Rgb32f {
    let w = r.width;
    let mut out = Rgb32f::new(w, r.height);
    if w == 0 || r.height == 0 {
        return out;
    }
    let tiles_x = w.div_ceil(TILE);
    let mut tiles: Vec<Vec<&mut [[f32; 3]]>> = (0..tiles_x * r.height.div_ceil(TILE)).map(|_| Vec::with_capacity(TILE)).collect();
    for (y, row) in out.data.chunks_mut(w).enumerate() {
        for (tx, segment) in row.chunks_mut(TILE).enumerate() {
            tiles[(y / TILE) * tiles_x + tx].push(segment);
        }
    }
    tiles.into_par_iter().enumerate().for_each_init(TileScratch::default, |scratch, (i, mut rows)| {
        let (tx, ty) = (i % tiles_x, i / tiles_x);
        tile_into(m, scratch, (r.x + tx * TILE, r.y + ty * TILE), &mut rows);
    });
    out
}

fn three_rows(v: &[f32], at: usize, width: usize) -> [&[f32]; 3] {
    [&v[at - width..][..width], &v[at..][..width], &v[at + width..][..width]]
}

/// Linear camera RGB (treated as sRGB/D65 primaries for the homogeneity metric only) → CIELab.
#[inline]
fn lab(p: [f32; 3]) -> [f32; 3] {
    let x = (0.4124 * p[0] + 0.3576 * p[1] + 0.1805 * p[2]) / 0.95047;
    let y = 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2];
    let z = (0.0193 * p[0] + 0.1192 * p[1] + 0.9505 * p[2]) / 1.08883;
    #[inline]
    fn f(t: f32) -> f32 {
        if t > 0.008856 { cbrt(t) } else { 7.787 * t + 16.0 / 116.0 }
    }
    let (fx, fy, fz) = (f(x), f(y), f(z));
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

// why: Filmlab: the platform's cbrtf is a call per channel (a third of the demosaic); FreeBSD's cbrtf (a 5-bit
// estimate from the exponent, two Halley steps in f64), which is what Rust links on wasm32, inlines and vectorises.
// For every f32 Lab takes the root of (above 0.008856, +inf included) it equals macOS's cbrtf: checked on all
// 1,131,341,630 of them (scratchpad mathcheck)
#[inline(always)]
fn cbrt(x: f32) -> f32 {
    const B1: u32 = 709_958_130;
    let bits = x.to_bits();
    let d = f64::from(x);
    let t = f64::from(f32::from_bits(bits / 3 + B1));
    let r = t * t * t;
    let t = t * (d + d + r) / (d + r + r);
    let r = t * t * t;
    let t = t * (d + d + r) / (d + r + r);
    if bits >= 0x7f80_0000 { x + x } else { t as f32 }
}

fn tile_into<S: Samples>(m: &S, sc: &mut TileScratch, (x0, y0): (usize, usize), rows: &mut [&mut [[f32; 3]]]) {
    let (tw, th) = (rows.first().map_or(0, |row| row.len()), rows.len());
    let (mw, mh, cfa) = (m.width(), m.height(), m.cfa());
    let is_bayer = cfa.is_bayer();
    let (bw, bh) = (tw + 2 * MARGIN, th + 2 * MARGIN);
    let n = bw * bh;
    sc.ensure(n);
    let (ox, oy) = (x0 as isize - MARGIN as isize, y0 as isize - MARGIN as isize);
    let mos = &mut sc.mos[..n];
    let col = &mut sc.col[..n];
    let interior_x = ox >= 0 && ox as usize + bw <= mw;
    let cfa_w = cfa.width;
    let mut period = [0u8; 16];
    for (y, (mrow, crow)) in mos.chunks_exact_mut(bw).zip(col.chunks_exact_mut(bw)).enumerate() {
        let ry = super::reflect(oy + y as isize, mh);
        if interior_x {
            m.row_into(ox as usize, ry, mrow);
            if !is_bayer {
                for (k, slot) in period[..cfa_w].iter_mut().enumerate() {
                    *slot = cfa.color_at(ox as usize + k, ry);
                }
                for (c, &p) in crow.iter_mut().zip(period[..cfa_w].iter().cycle()) {
                    *c = p;
                }
            } else {
                let c0 = cfa.color_at(ox as usize, ry);
                let c1 = cfa.color_at(ox as usize + 1, ry);
                for pair in crow.chunks_mut(2) {
                    pair[0] = c0;
                    if pair.len() > 1 {
                        pair[1] = c1;
                    }
                }
            }
        } else {
            for (x, (mv, cv)) in mrow.iter_mut().zip(crow.iter_mut()).enumerate() {
                let rx = super::reflect(ox + x as isize, mw);
                *mv = m.sample(rx, ry);
                *cv = cfa.color_at(rx, ry);
            }
        }
    }
    let gh = &mut sc.gh[..n];
    let gv = &mut sc.gv[..n];
    let d1 = MARGIN - 3;
    for y in d1..bh - d1 {
        let row_off = y * bw;
        for x in d1..bw - d1 {
            let i = row_off + x;
            let c = mos[i];
            if col[i] == 1 {
                gh[i] = c;
                gv[i] = c;
                continue;
            }
            let (l, r) = (mos[i - 1], mos[i + 1]);
            let est = (l + r) * 0.5 + (2.0 * c - mos[i - 2] - mos[i + 2]) * 0.25;
            gh[i] = super::clamp_between(est, l, r);
            let (u, d) = (mos[i - bw], mos[i + bw]);
            let est = (u + d) * 0.5 + (2.0 * c - mos[i - 2 * bw] - mos[i + 2 * bw]) * 0.25;
            gv[i] = super::clamp_between(est, u, d);
        }
    }
    let set = |p: [f32; 3], c: u8, v: f32| [if c == 0 { v } else { p[0] }, if c == 1 { v } else { p[1] }, if c >= 2 { v } else { p[2] }];
    let complete = |g: &[f32], rgb: &mut [[f32; 3]], lab_of: &mut [[f32; 3]]| {
        let d2 = MARGIN - 2;
        for y in d2..bh - d2 {
            let row_off = y * bw;
            let ([m_up, m_mid, m_down], [g_up, g_mid, g_down]) = (three_rows(mos, row_off, bw), three_rows(g, row_off, bw));
            let (c_mid, c_down) = (&col[row_off..][..bw], &col[row_off + bw..][..bw]);
            let out = &mut rgb[row_off..][..bw];
            for x in d2..bw - d2 {
                let own = c_mid[x];
                let gvv = g_mid[x];
                let p = if own == 1 {
                    let p = set([0.0, gvv, 0.0], c_mid[x + 1], gvv + ((m_mid[x - 1] - g_mid[x - 1]) + (m_mid[x + 1] - g_mid[x + 1])) * 0.5);
                    set(p, c_down[x], gvv + ((m_up[x] - g_up[x]) + (m_down[x] - g_down[x])) * 0.5)
                } else {
                    let p = set([0.0, gvv, 0.0], own, m_mid[x]);
                    let diag = (m_up[x - 1] - g_up[x - 1]) + (m_up[x + 1] - g_up[x + 1]) + (m_down[x - 1] - g_down[x - 1]) + (m_down[x + 1] - g_down[x + 1]);
                    set(p, 2 - own, gvv + diag * 0.25)
                };
                out[x] = p;
            }
            let span = row_off + d2..row_off + bw - d2;
            for (l, &p) in lab_of[span.clone()].iter_mut().zip(&rgb[span]) {
                *l = lab(p);
            }
        }
    };
    let rh = &mut sc.rh[..n];
    let lh = &mut sc.lh[..n];
    complete(gh, rh, lh);
    let rv = &mut sc.rv[..n];
    let lv = &mut sc.lv[..n];
    complete(gv, rv, lv);

    let dl = |a: &[f32; 3], b: &[f32; 3]| (a[0] - b[0]).abs();
    let dc = |a: &[f32; 3], b: &[f32; 3]| {
        let da = a[1] - b[1];
        let db = a[2] - b[2];
        da * da + db * db
    };
    let hh = &mut sc.hh[..n];
    let hv = &mut sc.hv[..n];
    let d3 = MARGIN - 1;
    for y in d3..bh - d3 {
        let row_off = y * bw;
        for x in d3..bw - d3 {
            let i = row_off + x;
            let (l, r, u, d) = (i - 1, i + 1, i - bw, i + bw);
            let (a, b) = (lh[i], lv[i]);
            let dlh = [dl(&a, &lh[l]), dl(&a, &lh[r]), dl(&a, &lh[u]), dl(&a, &lh[d])];
            let dch = [dc(&a, &lh[l]), dc(&a, &lh[r]), dc(&a, &lh[u]), dc(&a, &lh[d])];
            let dlv = [dl(&b, &lv[l]), dl(&b, &lv[r]), dl(&b, &lv[u]), dl(&b, &lv[d])];
            let dcv = [dc(&b, &lv[l]), dc(&b, &lv[r]), dc(&b, &lv[u]), dc(&b, &lv[d])];
            let eps_l = dlh[0].max(dlh[1]).min(dlv[2].max(dlv[3]));
            let eps_c = dch[0].max(dch[1]).min(dcv[2].max(dcv[3]));
            hh[i] = u8::from(dlh[0] <= eps_l && dch[0] <= eps_c)
                + u8::from(dlh[1] <= eps_l && dch[1] <= eps_c)
                + u8::from(dlh[2] <= eps_l && dch[2] <= eps_c)
                + u8::from(dlh[3] <= eps_l && dch[3] <= eps_c);
            hv[i] = u8::from(dlv[0] <= eps_l && dcv[0] <= eps_c)
                + u8::from(dlv[1] <= eps_l && dcv[1] <= eps_c)
                + u8::from(dlv[2] <= eps_l && dcv[2] <= eps_c)
                + u8::from(dlv[3] <= eps_l && dcv[3] <= eps_c);
        }
    }
    let hh_h = &mut sc.hh_h[..n];
    let hv_h = &mut sc.hv_h[..n];
    for y in d3..bh - d3 {
        let row_off = y * bw;
        for x in MARGIN..bw - MARGIN {
            let i = row_off + x;
            hh_h[i] = hh[i - 1] + hh[i] + hh[i + 1];
            hv_h[i] = hv[i - 1] + hv[i] + hv[i + 1];
        }
    }
    for (y, dst_row) in rows.iter_mut().enumerate() {
        let start = (y + MARGIN) * bw + MARGIN;
        let len = dst_row.len();
        let (h_up, h_mid, h_down) = (&hh_h[start - bw..][..len], &hh_h[start..][..len], &hh_h[start + bw..][..len]);
        let (v_up, v_mid, v_down) = (&hv_h[start - bw..][..len], &hv_h[start..][..len], &hv_h[start + bw..][..len]);
        let (rh_row, rv_row) = (&rh[start..start + len], &rv[start..start + len]);
        for x in 0..len {
            let sh = h_up[x] + h_mid[x] + h_down[x];
            let sv = v_up[x] + v_mid[x] + v_down[x];
            let (a, b) = (rh_row[x], rv_row[x]);
            let mean = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5, (a[2] + b[2]) * 0.5];
            let pick = if sh > sv { a } else { b };
            dst_row[x] = if sh == sv { mean } else { pick };
        }
    }
}
