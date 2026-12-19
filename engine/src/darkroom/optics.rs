use rayon::prelude::*;

use crate::film::{Scene, next_id};
use crate::pyramid::{blur_into, blur_separable};
use crate::texture::{Region, Size};

use super::curves::fast_sqrt;
use super::mtf::spatial_gaussian;
use super::sampling::resize_area;

const BLOOM_SHORT: usize = 320;

pub struct BloomField {
    pub id: u64,
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<[f32; 3]>,
    pub(crate) fraction: f32,
}

impl Drop for BloomField {
    fn drop(&mut self) {
        crate::gpu::forget_bloom(self.id);
    }
}

fn corner_tangent_squared(scale: f32, format_ratio: f64) -> f32 {
    let corner_ev = -0.38 * f64::from(scale) * format_ratio.powf(0.30);
    (2.0f64.powf(-corner_ev / 2.0) - 1.0).max(0.0) as f32
}

impl BloomField {
    pub fn build(scene: &Scene, format_mm: f32, scale: f32) -> Option<BloomField> {
        let sw = scene.region.w;
        let sh = scene.region.h;
        if scale <= 0.0 || sw.min(sh) <= 64 {
            return None;
        }
        let fmt = f64::from(24.0 / format_mm);
        let tan_sq = corner_tangent_squared(scale, fmt);
        let short = sw.min(sh);
        let target = BLOOM_SHORT.min(short);
        let lw = sw * target / short;
        let lh = sh * target / short;
        let cx = (lw - 1) as f32 * 0.5;
        let cy = (lh - 1) as f32 * 0.5;
        let falloff_scale = 4.0 * tan_sq / (lw * lw + lh * lh) as f32;
        let sz_lo = Size { w: lw, h: lh };
        let mut small = resize_area(&scene.rgb, Size { w: sw, h: sh }, sz_lo, |p| p.map(|v| v.max(0.0)));
        small.par_chunks_mut(lw).enumerate().for_each(|(j, row)| {
            let dy = j as f32 - cy;
            for (i, dst) in row.iter_mut().enumerate() {
                let dx = i as f32 - cx;
                let cos2 = 1.0 / (1.0 + (dx * dx + dy * dy) * falloff_scale);
                *dst = dst.map(|v| v * (cos2 * cos2));
            }
        });
        let se = (lw.min(lh) as f64) * fmt.sqrt();
        let s1 = (se * 0.008).max(1.0);
        let s2 = (se * 0.028).max(2.5);
        let k1 = spatial_gaussian(s1, 32);
        let k2 = spatial_gaussian(s2, 48);
        let r_lo = Region::whole(lw, lh);
        let rgb = scatter(&small, r_lo, r_lo, sz_lo, &k1, &k2);
        Some(BloomField { id: next_id(), w: lw, h: lh, rgb, fraction: 0.024 * scale })
    }

    pub fn sample(&self, u: f32, v: f32) -> [f32; 3] {
        let fx = (u * self.w as f32 - 0.5).clamp(0.0, (self.w - 1) as f32);
        let fy = (v * self.h as f32 - 0.5).clamp(0.0, (self.h - 1) as f32);
        let ix = (fx.floor() as usize).min(self.w - 2);
        let iy = (fy.floor() as usize).min(self.h - 2);
        let tx = fx - ix as f32;
        let ty = fy - iy as f32;
        let p00 = self.rgb[iy * self.w + ix];
        let p10 = self.rgb[iy * self.w + ix + 1];
        let p01 = self.rgb[(iy + 1) * self.w + ix];
        let p11 = self.rgb[(iy + 1) * self.w + ix + 1];
        let one_tx = 1.0 - tx;
        let one_ty = 1.0 - ty;
        let mut out = [0.0f32; 3];
        for c in 0..3 {
            let lo = p00[c] * one_tx + p10[c] * tx;
            let hi = p01[c] * one_tx + p11[c] * tx;
            out[c] = lo * one_ty + hi * ty;
        }
        out
    }
}

fn scatter(src: &[[f32; 3]], src_r: Region, dst_r: Region, frame: Size, tight: &[f32], wide: &[f32]) -> Vec<[f32; 3]> {
    let mut halo = blur_separable(src, src_r, dst_r, frame, tight);
    blur_into(src, src_r, &mut halo, dst_r, frame, wide, |a, b| 0.6 * a + 0.4 * b);
    halo
}

pub struct OpticsPlan {
    pub active: bool,
    pub tan_corner_sq: f32,
    pub ca_scale: f32,
    pub soft_kernel: Vec<f32>,
    pub glow_skirt: f32,
    pub glow_tight: Vec<f32>,
    pub glow_wide: Vec<f32>,
    pub margin: usize,
    pub cx: f32,
    pub cy: f32,
    pub blur_margin: usize,
    pub inv_half_diag_sq: f32,
    pub frame: Size,
}

impl OpticsPlan {
    pub fn build(frame: Size, format_mm: f32, scale: f32) -> OpticsPlan {
        let cx = (frame.w.saturating_sub(1)) as f32 * 0.5;
        let cy = (frame.h.saturating_sub(1)) as f32 * 0.5;
        let half_diag = 0.5 * ((frame.w * frame.w + frame.h * frame.h) as f64).sqrt();
        let inv_half_diag = (1.0 / half_diag.max(1.0)) as f32;
        let inv_half_diag_sq = inv_half_diag * inv_half_diag;
        if scale <= 0.0 || frame.short_edge() <= 64 {
            return OpticsPlan {
                active: false,
                tan_corner_sq: 0.0,
                ca_scale: 0.0,
                soft_kernel: vec![1.0],
                glow_skirt: 0.0,
                glow_tight: vec![1.0],
                glow_wide: vec![1.0],
                margin: 0,
                cx,
                cy,
                blur_margin: 0,
                inv_half_diag_sq,
                frame,
            };
        }
        let fmt = f64::from(24.0 / format_mm);
        let px = frame.w.max(frame.h) as f64 / 2000.0;
        let character = f64::from(scale) * px * fmt.sqrt();
        let tan_corner_sq = corner_tangent_squared(scale, fmt);
        let soft_kernel = spatial_gaussian(0.45 * character, 8);
        let glow_skirt = (0.016 * f64::from(scale) * fmt.powf(0.75)) as f32;
        let glow_tight = spatial_gaussian(2.2 * px * fmt, 16);
        let glow_wide = spatial_gaussian(5.0 * px * fmt, 24);
        let blur_margin = soft_kernel.len().max(glow_tight.len()).max(glow_wide.len()) / 2;
        let corner_shift = (0.35 * character) as f32;
        OpticsPlan {
            active: true,
            tan_corner_sq,
            ca_scale: corner_shift * inv_half_diag,
            soft_kernel,
            glow_skirt,
            glow_tight,
            glow_wide,
            margin: blur_margin + corner_shift.ceil() as usize,
            cx,
            cy,
            blur_margin,
            inv_half_diag_sq,
            frame,
        }
    }
}

fn smoothstep_soft(x: f32) -> f32 {
    let inv_span = 1.0f32 / (1.0f32 - 0.78f32);
    let t = ((x - 0.78f32) * inv_span).clamp(0.0, 1.0);
    (t * t) * (3.0 - 2.0 * t)
}

fn disperse(src: &[[f32; 3]], region: Region, x: isize, y: isize, shift_x: f32, shift_y: f32) -> [f32; 3] {
    let sample = |x, y, channel: usize| src[region.row(y) * region.w + region.column(x)][channel].max(0.0);
    let whole_x = shift_x.floor();
    let whole_y = shift_y.floor();
    let tx = shift_x - whole_x;
    let ty = shift_y - whole_y;
    let shifted = |channel, direction: isize| {
        let x0 = x + direction * whole_x as isize;
        let y0 = y + direction * whole_y as isize;
        let row = |y| {
            let a = sample(x0, y, channel);
            let b = sample(x0 + direction, y, channel);
            a + (b - a) * tx
        };
        let top = row(y0);
        top + (row(y0 + direction) - top) * ty
    };
    [shifted(0, -1), sample(x, y, 1), shifted(2, 1)]
}

pub fn apply_optics_cpu(src: &[[f32; 3]], src_r: Region, dst_r: Region, frame: Size, plan: &OpticsPlan, bloom: Option<&BloomField>) -> Vec<[f32; 3]> {
    if !plan.active {
        let mut out = vec![[0.0f32; 3]; dst_r.w * dst_r.h];
        out.par_chunks_mut(dst_r.w.max(1)).enumerate().for_each(|(j, row)| {
            let sy = (dst_r.y + j).saturating_sub(src_r.y);
            for (i, slot) in row.iter_mut().enumerate() {
                let sx = (dst_r.x + i).saturating_sub(src_r.x);
                let p = src[sy * src_r.w + sx];
                *slot = [p[0].max(0.0), p[1].max(0.0), p[2].max(0.0)];
            }
        });
        return out;
    }

    let ca_r = dst_r.grown(plan.blur_margin, frame);
    let mut after_ca = vec![[0.0f32; 3]; ca_r.w * ca_r.h];
    after_ca.par_chunks_mut(ca_r.w.max(1)).enumerate().for_each(|(j, row)| {
        let py = ca_r.y + j;
        let dy = py as f32 - plan.cy;
        for (i, dst) in row.iter_mut().enumerate() {
            let px = ca_r.x + i;
            let dx = px as f32 - plan.cx;
            let r2 = (dx * dx + dy * dy) * plan.inv_half_diag_sq;
            let shift = plan.ca_scale * r2;
            *dst = disperse(src, src_r, px as isize, py as isize, dx * shift, dy * shift);
        }
    });

    let halo = scatter(&after_ca, ca_r, dst_r, frame, &plan.glow_tight, &plan.glow_wide);
    let fraction = bloom.map_or(0.0, |field| field.fraction);
    let inv_w = 1.0 / frame.w as f32;
    let inv_h = 1.0 / frame.h as f32;
    let mut out = blur_separable(&after_ca, ca_r, dst_r, frame, &plan.soft_kernel);
    out.par_chunks_mut(dst_r.w.max(1)).enumerate().for_each(|(j, row)| {
        let py = dst_r.y + j;
        let dy = py as f32 - plan.cy;
        let v_coord = (py as f32 + 0.5) * inv_h;
        let ca_y = py - ca_r.y;
        for (i, dst) in row.iter_mut().enumerate() {
            let px = dst_r.x + i;
            let dx = px as f32 - plan.cx;
            let r2 = (dx * dx + dy * dy) * plan.inv_half_diag_sq;
            let r = fast_sqrt(r2);
            let soft_w = smoothstep_soft(r);
            let cos2 = 1.0 / (1.0 + r2 * plan.tan_corner_sq);
            let falloff = cos2 * cos2;
            let base = after_ca[ca_y * ca_r.w + (px - ca_r.x)];
            let glow = halo[j * dst_r.w + i];
            let bl = bloom.map_or([0.0; 3], |bf| bf.sample((px as f32 + 0.5) * inv_w, v_coord));
            for c in 0..3 {
                let softened = base[c] + soft_w * (dst[c] - base[c]);
                let glowed = softened + plan.glow_skirt * (glow[c] - softened);
                let direct = glowed * falloff;
                dst[c] = (direct + fraction * (bl[c] - direct)).max(0.0);
            }
        }
    });
    out
}
