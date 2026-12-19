use rayon::prelude::*;

use crate::film::{Scene, exp2_table, fast_exp2, next_id};
use crate::texture::{Region, Size};

use super::sampling::resize_area;

const LUMA_2020: [f32; 3] = [0.2627, 0.6780, 0.0593];
const REC2020_TO_SRGB: [[f32; 3]; 3] = [
    [1.6605, -0.5876, -0.0728],
    [-0.1246, 1.1329, -0.0083],
    [-0.0182, -0.1006, 1.1187],
];
const RAYLEIGH_AIRLIGHT: [f32; 3] = [0.74, 0.97, 1.36];
const Z_MIN_M: f32 = 0.1;
const Z_CAP_M: f32 = 3000.0;
const SKY_GAP_DECADES: f32 = 0.6;
const BIN_DECADES: f32 = 0.18;
const LOG_L_FLOOR: f32 = 0.004;
const TEXTURE_GAIN: [f32; 2] = [0.07, 0.24];
const FORM_GAIN: [f32; 2] = [0.08, 0.24];
const LIGHT_R2_RANGE: [f32; 2] = [0.05, 0.18];
const LIGHT_GAIN: f32 = 0.15;
const LIGHT_SCALE: f32 = 0.5;
const AO_SCALE: f32 = 1.0;
const DEPTH_FIELD_MAX_EDGE: usize = 768;
const GRID_BUFFER_FLOATS: usize = 4 << 20;

#[derive(Clone)]
pub struct DepthMap {
    pub id: u64,
    pub width: usize,
    pub height: usize,
    pub metres: Vec<f32>,
    pub f_px: f32,
    pub relative: bool,
}

impl DepthMap {
    pub fn new(width: usize, height: usize, metres: Vec<f32>, f_px: f32) -> DepthMap {
        DepthMap { id: next_id(), width, height, metres, f_px, relative: false }
    }

    pub fn with_relative_scale(self) -> DepthMap {
        DepthMap { relative: true, ..self }
    }

    pub fn synthetic(width: usize, height: usize) -> DepthMap {
        let mut metres = vec![0.0f32; width * height];
        for j in 0..height {
            let v = j as f32 / (height.saturating_sub(1).max(1)) as f32;
            for i in 0..width {
                let u = i as f32 / (width.saturating_sub(1).max(1)) as f32;
                let horizon = 0.34 + 0.03 * (u * std::f32::consts::TAU).sin();
                let dx = u - 0.52;
                let dy = (v - 0.62) * 1.25;
                let subject = (dx * dx + dy * dy).sqrt();
                let z = if subject < 0.22 {
                    2.4 + 1.2 * (subject / 0.22)
                } else if v < horizon {
                    Z_CAP_M
                } else {
                    let t = ((v - horizon) / (1.0 - horizon).max(1e-3)).clamp(0.0, 1.0);
                    let log_z = 2.15 - 1.55 * t.powf(0.75);
                    10.0f32.powf(log_z)
                };
                metres[j * width + i] = z;
            }
        }
        let f_px = width.max(height) as f32 * 0.85;
        DepthMap::new(width, height, metres, f_px)
    }

    pub fn resample(&self, w: usize, h: usize, out_to_norm: [f64; 6]) -> (Vec<f32>, f32) {
        let mut out = vec![Z_CAP_M; w * h];
        let dw = self.width;
        let dh = self.height;
        if dw < 2 || dh < 2 || self.metres.len() != dw * dh {
            return (out, self.f_px);
        }
        let [a, b, tx, c, d, ty] = out_to_norm;
        let dw_m1 = (dw - 1) as f64;
        let dh_m1 = (dh - 1) as f64;
        out.par_chunks_mut(w.max(1)).enumerate().for_each(|(j, row)| {
            let py = j as f64 + 0.5;
            for (i, slot) in row.iter_mut().enumerate() {
                let px = i as f64 + 0.5;
                let nx = (a * px + b * py + tx).clamp(0.0, 1.0);
                let ny = (c * px + d * py + ty).clamp(0.0, 1.0);
                let fx = nx * dw_m1;
                let fy = ny * dh_m1;
                let ix = (fx.floor() as usize).min(dw - 2);
                let iy = (fy.floor() as usize).min(dh - 2);
                let u = (fx - ix as f64) as f32;
                let v = (fy - iy as f64) as f32;
                let samples = [
                    self.metres[iy * dw + ix],
                    self.metres[iy * dw + ix + 1],
                    self.metres[(iy + 1) * dw + ix],
                    self.metres[(iy + 1) * dw + ix + 1],
                ];
                let ws = [(1.0 - u) * (1.0 - v), u * (1.0 - v), (1.0 - u) * v, u * v];
                let mut sky_w = 0.0f32;
                let mut val_w = 0.0f32;
                let mut val_sum = 0.0f32;
                for (z, wt) in samples.into_iter().zip(ws) {
                    if !z.is_finite() || z <= 0.0 || z >= Z_CAP_M {
                        sky_w += wt;
                    } else {
                        val_w += wt;
                        val_sum += wt * z.clamp(Z_MIN_M, Z_CAP_M);
                    }
                }
                *slot = if sky_w >= 0.5 || val_w <= 1e-6 { Z_CAP_M } else { val_sum / val_w };
            }
        });
        let depth_pixels_per_output_pixel = (a * dw as f64).hypot(c * dh as f64);
        let f_px = (f64::from(self.f_px) / depth_pixels_per_output_pixel.max(1e-9)) as f32;
        (out, f_px.max(10.0))
    }
}

pub struct DepthField {
    pub id: u64,
    pub w: usize,
    pub h: usize,
    pub air_rgb: [f32; 3],
    pub scene_maps: Vec<[f32; 4]>,
    pub print_maps: Vec<[f32; 2]>,
    pub subject_weight: Vec<f32>,
}

impl Drop for DepthField {
    fn drop(&mut self) {
        crate::gpu::forget_depth(self.id);
    }
}

impl DepthField {
    pub fn to_bytes(&self) -> Vec<u8> {
        let len = self.w * self.h;
        let mut out = Vec::with_capacity(20 + len * 28);
        out.extend_from_slice(&(self.w as u32).to_le_bytes());
        out.extend_from_slice(&(self.h as u32).to_le_bytes());
        for v in self.air_rgb {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for p in &self.scene_maps {
            for v in *p {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        for p in &self.print_maps {
            for v in *p {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        for &v in &self.subject_weight {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<DepthField> {
        if bytes.len() < 20 {
            return None;
        }
        let rd_u32 = |at: usize| Some(u32::from_le_bytes(bytes[at..at + 4].try_into().ok()?));
        let rd_f32 = |at: usize| Some(f32::from_le_bytes(bytes[at..at + 4].try_into().ok()?));
        let w = rd_u32(0)? as usize;
        let h = rd_u32(4)? as usize;
        let len = w.checked_mul(h)?;
        let expected = 20usize.checked_add(len.checked_mul(28)?)?;
        if w == 0 || h == 0 || bytes.len() != expected {
            return None;
        }
        let air_rgb = [rd_f32(8)?, rd_f32(12)?, rd_f32(16)?];
        let mut at = 20usize;
        let mut scene_maps = Vec::with_capacity(len);
        for _ in 0..len {
            scene_maps.push([rd_f32(at)?, rd_f32(at + 4)?, rd_f32(at + 8)?, rd_f32(at + 12)?]);
            at += 16;
        }
        let mut print_maps = Vec::with_capacity(len);
        for _ in 0..len {
            print_maps.push([rd_f32(at)?, rd_f32(at + 4)?]);
            at += 8;
        }
        let mut subject_weight = Vec::with_capacity(len);
        for _ in 0..len {
            subject_weight.push(rd_f32(at)?);
            at += 4;
        }
        Some(DepthField { id: next_id(), w, h, air_rgb, scene_maps, print_maps, subject_weight })
    }
}

fn luma2020(c: [f32; 3]) -> f32 {
    (LUMA_2020[0] * c[0] + LUMA_2020[1] * c[1]) + LUMA_2020[2] * c[2]
}

fn unit_luma(c: [f32; 3]) -> [f32; 3] {
    let y = luma2020(c).max(1e-6);
    [c[0] / y, c[1] / y, c[2] / y]
}

fn smoothstep(x: f32, lo: f32, hi: f32) -> f32 {
    let t = ((x - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn percentile_f32(vals: &[f32], q: f64) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s: Vec<f32> = vals.iter().copied().filter(|v| v.is_finite()).collect();
    if s.is_empty() {
        return 0.0;
    }
    let pos = (q / 100.0).clamp(0.0, 1.0) * (s.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(s.len() - 1);
    let f = (pos - lo as f64) as f32;
    let (_, &mut lo_v, right) = s.select_nth_unstable_by(lo, f32::total_cmp);
    let hi_v = if hi == lo { lo_v } else { right.iter().copied().fold(f32::INFINITY, f32::min) };
    lo_v + (hi_v - lo_v) * f
}

fn resize_box(src: &[f32], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<f32> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    resize_area(src.as_chunks::<1>().0, Size { w: sw, h: sh }, Size { w: dw, h: dh }, std::convert::identity).into_flattened()
}

fn resize_bilinear(src: &[f32], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<f32> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let mut out = vec![0.0f32; dw * dh];
    let sx_scale = sw as f32 / dw.max(1) as f32;
    let sy_scale = sh as f32 / dh.max(1) as f32;
    let max_x = sw.saturating_sub(1) as f32;
    let max_y = sh.saturating_sub(1) as f32;
    out.par_chunks_mut(dw.max(1)).enumerate().for_each(|(j, row)| {
        let fy = ((j as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, max_y);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let ty = fy - y0 as f32;
        for (i, slot) in row.iter_mut().enumerate() {
            let fx = ((i as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let tx = fx - x0 as f32;
            let p00 = src[y0 * sw + x0];
            let p10 = src[y0 * sw + x1];
            let p01 = src[y1 * sw + x0];
            let p11 = src[y1 * sw + x1];
            let lo = p00 + (p10 - p00) * tx;
            let hi = p01 + (p11 - p01) * tx;
            *slot = lo + (hi - lo) * ty;
        }
    });
    out
}

fn box_filter_nearest(src: &[f32], w: usize, h: usize, radius: usize) -> Vec<f32> {
    if radius == 0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let r = radius as isize;
    let inv = 1.0 / (2 * radius + 1) as f32;
    let mut tmp = vec![0.0f32; w * h];
    tmp.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let src_row = &src[y * w..][..w];
        let mut acc = 0.0f32;
        for k in -r..=r {
            acc += src_row[k.clamp(0, w as isize - 1) as usize];
        }
        row[0] = acc * inv;
        for (x, slot) in row.iter_mut().enumerate().skip(1) {
            let add_i = (x as isize + r).min(w as isize - 1) as usize;
            let sub_i = (x as isize - 1 - r).max(0) as usize;
            acc += src_row[add_i] - src_row[sub_i];
            *slot = acc * inv;
        }
    });
    let mut out = vec![0.0f32; w * h];
    const STRIP: usize = 64;
    let n_strips = w.div_ceil(STRIP);
    let strips: Vec<(usize, Vec<f32>)> = (0..n_strips)
        .into_par_iter()
        .map(|s| {
            let x0 = s * STRIP;
            let sw = (w - x0).min(STRIP);
            let mut col = vec![0.0f32; sw];
            for k in -r..=r {
                let sy = k.clamp(0, h as isize - 1) as usize;
                let row = &tmp[sy * w + x0..][..sw];
                for (c, &v) in col.iter_mut().zip(row) {
                    *c += v;
                }
            }
            let mut buf = vec![0.0f32; h * sw];
            for (slot, &c) in buf[..sw].iter_mut().zip(&col) {
                *slot = c * inv;
            }
            for y in 1..h {
                let add_y = (y as isize + r).min(h as isize - 1) as usize;
                let sub_y = (y as isize - 1 - r).max(0) as usize;
                let add_row = &tmp[add_y * w + x0..][..sw];
                let sub_row = &tmp[sub_y * w + x0..][..sw];
                let dst = &mut buf[y * sw..][..sw];
                for x in 0..sw {
                    let acc = col[x] + add_row[x] - sub_row[x];
                    col[x] = acc;
                    dst[x] = acc * inv;
                }
            }
            (x0, buf)
        })
        .collect();
    for (x0, buf) in strips {
        let sw = (w - x0).min(STRIP);
        for y in 0..h {
            out[y * w + x0..][..sw].copy_from_slice(&buf[y * sw..][..sw]);
        }
    }
    out
}

fn box_radii_for_gaussian(sigma: f64) -> [usize; 3] {
    let w_ideal = (4.0 * sigma * sigma + 1.0).sqrt();
    let mut wl = w_ideal.floor() as usize;
    if wl.is_multiple_of(2) {
        wl = wl.saturating_sub(1);
    }
    wl = wl.max(1);
    let wu = wl + 2;
    let m_ideal = (12.0 * sigma * sigma - 3.0 * (wl * wl) as f64 - 12.0 * wl as f64 - 9.0) / (-4.0 * wl as f64 - 4.0);
    let m = (m_ideal.round() as isize).clamp(0, 3) as usize;
    let rl = wl / 2;
    let ru = wu / 2;
    [if m > 0 { rl } else { ru }, if m > 1 { rl } else { ru }, if m > 2 { rl } else { ru }]
}

fn gaussian_kernel(sigma: f64) -> Vec<f32> {
    if sigma <= 0.15 {
        return vec![1.0];
    }
    let r = (3.0 * sigma).ceil().max(1.0) as isize;
    let inv2s2 = -0.5 / (sigma * sigma);
    let raw: Vec<f64> = (-r..=r).map(|k| ((k * k) as f64 * inv2s2).exp()).collect();
    let sum: f64 = raw.iter().sum();
    raw.iter().map(|&v| (v / sum) as f32).collect()
}

fn gaussian_blur_with_kernel_serial(src: &[f32], w: usize, h: usize, ker: &[f32], tmp: &mut [f32], out: &mut [f32]) {
    let r = ker.len() / 2;
    if r == 0 || w == 0 || h == 0 {
        out.copy_from_slice(src);
        return;
    }
    let ri = r as isize;
    let wm1 = w as isize - 1;
    let hm1 = h as isize - 1;
    let left_end = r.min(w);
    for y in 0..h {
        let src_row = &src[y * w..][..w];
        let row = &mut tmp[y * w..][..w];
        for (x, slot) in row[..left_end].iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for (t, &wt) in ker.iter().enumerate() {
                let sx = (x as isize + t as isize - ri).clamp(0, wm1) as usize;
                acc += wt * src_row[sx];
            }
            *slot = acc;
        }
        if w > 2 * r {
            let mid_end = w - r;
            let mid = &mut row[r..mid_end];
            mid.fill(0.0);
            for (t, &wt) in ker.iter().enumerate() {
                let slice = &src_row[t..t + mid.len()];
                for (dst, &v) in mid.iter_mut().zip(slice) {
                    *dst += wt * v;
                }
            }
            for (offset, slot) in row[mid_end..].iter_mut().enumerate() {
                let x = mid_end + offset;
                let mut acc = 0.0f32;
                for (t, &wt) in ker.iter().enumerate() {
                    let sx = (x as isize + t as isize - ri).clamp(0, wm1) as usize;
                    acc += wt * src_row[sx];
                }
                *slot = acc;
            }
        } else {
            for (offset, slot) in row[left_end..].iter_mut().enumerate() {
                let x = left_end + offset;
                let mut acc = 0.0f32;
                for (t, &wt) in ker.iter().enumerate() {
                    let sx = (x as isize + t as isize - ri).clamp(0, wm1) as usize;
                    acc += wt * src_row[sx];
                }
                *slot = acc;
            }
        }
    }
    out.fill(0.0);
    for y in 0..h {
        let row = &mut out[y * w..][..w];
        for (t, &wt) in ker.iter().enumerate() {
            let sy = (y as isize + t as isize - ri).clamp(0, hm1) as usize;
            let src_row = &tmp[sy * w..][..w];
            for (slot, &v) in row.iter_mut().zip(src_row) {
                *slot += wt * v;
            }
        }
    }
}

fn gaussian_blur_nearest(src: &[f32], w: usize, h: usize, sigma: f64) -> Vec<f32> {
    if sigma <= 0.15 || w == 0 || h == 0 {
        return src.to_vec();
    }
    if sigma > 4.0 {
        let [r0, r1, r2] = box_radii_for_gaussian(sigma);
        let a = box_filter_nearest(src, w, h, r0);
        let b = box_filter_nearest(&a, w, h, r1);
        return box_filter_nearest(&b, w, h, r2);
    }
    let ker = gaussian_kernel(sigma);
    let r = ker.len() / 2;
    if r == 0 {
        return src.to_vec();
    }
    if w * h < 32_768 {
        let mut tmp = vec![0.0f32; w * h];
        let mut out = vec![0.0f32; w * h];
        gaussian_blur_with_kernel_serial(src, w, h, &ker, &mut tmp, &mut out);
        return out;
    }
    let mut tmp = vec![0.0f32; w * h];
    let ri = r as isize;
    let wm1 = w as isize - 1;
    tmp.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let src_row = &src[y * w..][..w];
        let left_end = r.min(w);
        for (x, slot) in row[..left_end].iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for (t, &wt) in ker.iter().enumerate() {
                let sx = (x as isize + t as isize - ri).clamp(0, wm1) as usize;
                acc += wt * src_row[sx];
            }
            *slot = acc;
        }
        if w > 2 * r {
            let mid_end = w - r;
            let mid = &mut row[r..mid_end];
            mid.fill(0.0);
            for (t, &wt) in ker.iter().enumerate() {
                let slice = &src_row[t..t + mid.len()];
                for (dst, &v) in mid.iter_mut().zip(slice) {
                    *dst += wt * v;
                }
            }
            for (offset, slot) in row[mid_end..].iter_mut().enumerate() {
                let x = mid_end + offset;
                let mut acc = 0.0f32;
                for (t, &wt) in ker.iter().enumerate() {
                    let sx = (x as isize + t as isize - ri).clamp(0, wm1) as usize;
                    acc += wt * src_row[sx];
                }
                *slot = acc;
            }
        } else {
            for (offset, slot) in row[left_end..].iter_mut().enumerate() {
                let x = left_end + offset;
                let mut acc = 0.0f32;
                for (t, &wt) in ker.iter().enumerate() {
                    let sx = (x as isize + t as isize - ri).clamp(0, wm1) as usize;
                    acc += wt * src_row[sx];
                }
                *slot = acc;
            }
        }
    });
    let mut out = vec![0.0f32; w * h];
    let hm1 = h as isize - 1;
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (t, &wt) in ker.iter().enumerate() {
            let sy = (y as isize + t as isize - ri).clamp(0, hm1) as usize;
            let src_row = &tmp[sy * w..][..w];
            for (slot, &v) in row.iter_mut().zip(src_row) {
                *slot += wt * v;
            }
        }
    });
    out
}

fn min_max_filter(src: &[f32], w: usize, h: usize, radius: usize) -> (Vec<f32>, Vec<f32>) {
    if radius == 0 || w == 0 || h == 0 {
        return (src.to_vec(), src.to_vec());
    }
    let mut hmin = vec![0.0f32; w * h];
    let mut hmax = vec![0.0f32; w * h];
    let m_h = if radius + 1 >= w { 0 } else { w + 2 * radius };
    hmin.par_chunks_mut(w)
        .zip(hmax.par_chunks_mut(w))
        .enumerate()
        .for_each_init(
            || (vec![0.0f32; m_h], vec![0.0f32; m_h], vec![0.0f32; m_h], vec![0.0f32; m_h]),
            |(pmin, pmax, smin, smax), (y, (rmin, rmax))| {
                let row = &src[y * w..][..w];
                if radius + 1 >= w {
                    let mut mn = f32::INFINITY;
                    let mut mx = f32::NEG_INFINITY;
                    for &v in row {
                        mn = mn.min(v);
                        mx = mx.max(v);
                    }
                    rmin.fill(mn);
                    rmax.fill(mx);
                    return;
                }
                let k = 2 * radius + 1;
                let m = w + 2 * radius;
                let at = |p: usize| row[p.saturating_sub(radius).min(w - 1)];
                for p in 0..m {
                    let v = at(p);
                    if p % k == 0 {
                        pmin[p] = v;
                        pmax[p] = v;
                    } else {
                        pmin[p] = pmin[p - 1].min(v);
                        pmax[p] = pmax[p - 1].max(v);
                    }
                }
                for p in (0..m).rev() {
                    let v = at(p);
                    if p == m - 1 || (p + 1) % k == 0 {
                        smin[p] = v;
                        smax[p] = v;
                    } else {
                        smin[p] = smin[p + 1].min(v);
                        smax[p] = smax[p + 1].max(v);
                    }
                }
                for x in 0..w {
                    rmin[x] = smin[x].min(pmin[x + k - 1]);
                    rmax[x] = smax[x].max(pmax[x + k - 1]);
                }
            },
        );

    let mut omin = vec![0.0f32; w * h];
    let mut omax = vec![0.0f32; w * h];
    const STRIP: usize = 64;
    let n_strips = w.div_ceil(STRIP);
    let strips: Vec<(usize, Vec<f32>, Vec<f32>)> = (0..n_strips)
        .into_par_iter()
        .map(|s| {
            let x0 = s * STRIP;
            let sw = (w - x0).min(STRIP);
            let mut bmin = vec![0.0f32; h * sw];
            let mut bmax = vec![0.0f32; h * sw];
            if radius + 1 >= h {
                let mut col_min = vec![f32::INFINITY; sw];
                let mut col_max = vec![f32::NEG_INFINITY; sw];
                for y in 0..h {
                    let r_mn = &hmin[y * w + x0..][..sw];
                    let r_mx = &hmax[y * w + x0..][..sw];
                    for x in 0..sw {
                        col_min[x] = col_min[x].min(r_mn[x]);
                        col_max[x] = col_max[x].max(r_mx[x]);
                    }
                }
                for y in 0..h {
                    bmin[y * sw..][..sw].copy_from_slice(&col_min);
                    bmax[y * sw..][..sw].copy_from_slice(&col_max);
                }
                return (x0, bmin, bmax);
            }
            let k = 2 * radius + 1;
            let m = h + 2 * radius;
            let mut pmin = vec![0.0f32; m * sw];
            let mut pmax = vec![0.0f32; m * sw];
            let mut smin = vec![0.0f32; m * sw];
            let mut smax = vec![0.0f32; m * sw];
            for p in 0..m {
                let sy = p.saturating_sub(radius).min(h - 1);
                let src_mn = &hmin[sy * w + x0..][..sw];
                let src_mx = &hmax[sy * w + x0..][..sw];
                if p % k == 0 {
                    pmin[p * sw..][..sw].copy_from_slice(src_mn);
                    pmax[p * sw..][..sw].copy_from_slice(src_mx);
                } else {
                    let (prev_mn, cur_mn) = pmin.split_at_mut(p * sw);
                    let prev_mn = &prev_mn[(p - 1) * sw..];
                    let cur_mn = &mut cur_mn[..sw];
                    let (prev_mx, cur_mx) = pmax.split_at_mut(p * sw);
                    let prev_mx = &prev_mx[(p - 1) * sw..];
                    let cur_mx = &mut cur_mx[..sw];
                    for x in 0..sw {
                        cur_mn[x] = prev_mn[x].min(src_mn[x]);
                        cur_mx[x] = prev_mx[x].max(src_mx[x]);
                    }
                }
            }
            for p in (0..m).rev() {
                let sy = p.saturating_sub(radius).min(h - 1);
                let src_mn = &hmin[sy * w + x0..][..sw];
                let src_mx = &hmax[sy * w + x0..][..sw];
                if p == m - 1 || (p + 1) % k == 0 {
                    smin[p * sw..][..sw].copy_from_slice(src_mn);
                    smax[p * sw..][..sw].copy_from_slice(src_mx);
                } else {
                    let (cur_mn, next_mn) = smin.split_at_mut((p + 1) * sw);
                    let cur_mn = &mut cur_mn[p * sw..];
                    let next_mn = &next_mn[..sw];
                    let (cur_mx, next_mx) = smax.split_at_mut((p + 1) * sw);
                    let cur_mx = &mut cur_mx[p * sw..];
                    let next_mx = &next_mx[..sw];
                    for x in 0..sw {
                        cur_mn[x] = next_mn[x].min(src_mn[x]);
                        cur_mx[x] = next_mx[x].max(src_mx[x]);
                    }
                }
            }
            for y in 0..h {
                let dst_mn = &mut bmin[y * sw..][..sw];
                let dst_mx = &mut bmax[y * sw..][..sw];
                let a_mn = &smin[y * sw..][..sw];
                let b_mn = &pmin[(y + k - 1) * sw..][..sw];
                let a_mx = &smax[y * sw..][..sw];
                let b_mx = &pmax[(y + k - 1) * sw..][..sw];
                for x in 0..sw {
                    dst_mn[x] = a_mn[x].min(b_mn[x]);
                    dst_mx[x] = a_mx[x].max(b_mx[x]);
                }
            }
            (x0, bmin, bmax)
        })
        .collect();
    for (x0, bmin, bmax) in strips {
        let sw = (w - x0).min(STRIP);
        for y in 0..h {
            omin[y * w + x0..][..sw].copy_from_slice(&bmin[y * sw..][..sw]);
            omax[y * w + x0..][..sw].copy_from_slice(&bmax[y * sw..][..sw]);
        }
    }
    (omin, omax)
}

fn guided_matte(maps: &[&[f32]], g1_full: &[f32], g2_full: &[f32], w: usize, h: usize, radius: f32, eps: f32) -> Vec<Vec<f32>> {
    let sub = 2usize;
    let lw = (w / sub).max(8);
    let lh = (h / sub).max(8);
    let r_lo = ((radius / sub as f32).round() as usize).max(1);
    let r_env = (radius.round() as usize).max(1);

    let (g1, g2) = rayon::join(|| resize_box(g1_full, w, h, lw, lh), || resize_box(g2_full, w, h, lw, lh));
    let g11: Vec<f32> = g1.iter().map(|&v| v * v).collect();
    let g12: Vec<f32> = g1.iter().zip(&g2).map(|(&a, &b)| a * b).collect();
    let g22: Vec<f32> = g2.iter().map(|&v| v * v).collect();
    let ((m1, m2), (b11, (b12, b22))) = rayon::join(
        || rayon::join(|| box_filter_nearest(&g1, lw, lh, r_lo), || box_filter_nearest(&g2, lw, lh, r_lo)),
        || {
            rayon::join(
                || box_filter_nearest(&g11, lw, lh, r_lo),
                || rayon::join(|| box_filter_nearest(&g12, lw, lh, r_lo), || box_filter_nearest(&g22, lw, lh, r_lo)),
            )
        },
    );

    let mut v11 = vec![0.0f32; lw * lh];
    let mut v12 = vec![0.0f32; lw * lh];
    let mut v22 = vec![0.0f32; lw * lh];
    let mut inv_det = vec![0.0f32; lw * lh];
    for i in 0..lw * lh {
        v11[i] = b11[i] - m1[i] * m1[i] + eps;
        v12[i] = b12[i] - m1[i] * m2[i];
        v22[i] = b22[i] - m2[i] * m2[i] + eps;
        let det = v11[i] * v22[i] - v12[i] * v12[i];
        inv_det[i] = if det.abs() > 1e-12 { 1.0 / det } else { 0.0 };
    }

    let sx_scale = lw as f32 / w.max(1) as f32;
    let sy_scale = lh as f32 / h.max(1) as f32;
    let max_x = lw.saturating_sub(1) as f32;
    let max_y = lh.saturating_sub(1) as f32;
    let col_lut: Vec<(usize, usize, f32)> = (0..w)
        .map(|i| {
            let fx = ((i as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(lw - 1);
            (x0, x1, fx - x0 as f32)
        })
        .collect();

    maps.par_iter()
        .map(|p| {
            let ((lo_env, hi_env), (ba1, ba2, bb)) = rayon::join(
                || min_max_filter(p, w, h, r_env),
                || {
                    let pl = resize_bilinear(p, w, h, lw, lh);
                    let g1p: Vec<f32> = g1.iter().zip(&pl).map(|(&a, &b)| a * b).collect();
                    let g2p: Vec<f32> = g2.iter().zip(&pl).map(|(&a, &b)| a * b).collect();
                    let (mp, (bg1p, bg2p)) = rayon::join(
                        || box_filter_nearest(&pl, lw, lh, r_lo),
                        || rayon::join(|| box_filter_nearest(&g1p, lw, lh, r_lo), || box_filter_nearest(&g2p, lw, lh, r_lo)),
                    );
                    let mut a1 = vec![0.0f32; lw * lh];
                    let mut a2 = vec![0.0f32; lw * lh];
                    let mut b = vec![0.0f32; lw * lh];
                    for i in 0..lw * lh {
                        let c1 = bg1p[i] - m1[i] * mp[i];
                        let c2 = bg2p[i] - m2[i] * mp[i];
                        a1[i] = (v22[i] * c1 - v12[i] * c2) * inv_det[i];
                        a2[i] = (v11[i] * c2 - v12[i] * c1) * inv_det[i];
                        b[i] = mp[i] - a1[i] * m1[i] - a2[i] * m2[i];
                    }
                    let (ba1, (ba2, bb)) = rayon::join(
                        || box_filter_nearest(&a1, lw, lh, r_lo),
                        || rayon::join(|| box_filter_nearest(&a2, lw, lh, r_lo), || box_filter_nearest(&b, lw, lh, r_lo)),
                    );
                    (ba1, ba2, bb)
                },
            );
            let mut out = vec![0.0f32; w * h];
            out.par_chunks_mut(w).enumerate().for_each(|(j, row)| {
                let fy = ((j as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, max_y);
                let y0 = fy.floor() as usize;
                let y1 = (y0 + 1).min(lh - 1);
                let ty = fy - y0 as f32;
                let y0_off = y0 * lw;
                let y1_off = y1 * lw;
                let row_off = j * w;
                let g1_row = &g1_full[row_off..][..w];
                let g2_row = &g2_full[row_off..][..w];
                let lo_row = &lo_env[row_off..][..w];
                let hi_row = &hi_env[row_off..][..w];
                for (i, (&(x0, x1, tx), dst)) in col_lut.iter().zip(row.iter_mut()).enumerate() {
                    let i00 = y0_off + x0;
                    let i10 = y0_off + x1;
                    let i01 = y1_off + x0;
                    let i11 = y1_off + x1;
                    let a1_lo = ba1[i00] + (ba1[i10] - ba1[i00]) * tx;
                    let a1_hi = ba1[i01] + (ba1[i11] - ba1[i01]) * tx;
                    let ma1 = a1_lo + (a1_hi - a1_lo) * ty;
                    let a2_lo = ba2[i00] + (ba2[i10] - ba2[i00]) * tx;
                    let a2_hi = ba2[i01] + (ba2[i11] - ba2[i01]) * tx;
                    let ma2 = a2_lo + (a2_hi - a2_lo) * ty;
                    let b_lo = bb[i00] + (bb[i10] - bb[i00]) * tx;
                    let b_hi = bb[i01] + (bb[i11] - bb[i01]) * tx;
                    let mb = b_lo + (b_hi - b_lo) * ty;
                    *dst = (ma1 * g1_row[i] + ma2 * g2_row[i] + mb).clamp(lo_row[i], hi_row[i]);
                }
            });
            out
        })
        .collect()
}

struct DepthGrid<'a> {
    w: usize,
    h: usize,
    nz: usize,
    gw: usize,
    gh: usize,
    cell: usize,
    zc: &'a [f32],
    weight: Option<&'a [f32]>,
    kz: Vec<f32>,
    kxy: Vec<f32>,
    x0: Vec<usize>,
    x1: Vec<usize>,
    fx: Vec<f32>,
}

#[derive(Clone, Copy, Default)]
struct SplatTap {
    at: usize,
    w0: f32,
    w1: f32,
}

struct CellRows {
    y0_off: usize,
    y1_off: usize,
    fy: f32,
}

struct Corners {
    at: [usize; 8],
    fx: f32,
    fy: f32,
    fz: f32,
}

impl Corners {
    fn blend(&self, grid: &[f32]) -> f32 {
        let [a000, a001, a010, a011, a100, a101, a110, a111] = self.at;
        let c00 = grid[a000] + (grid[a001] - grid[a000]) * self.fx;
        let c01 = grid[a010] + (grid[a011] - grid[a010]) * self.fx;
        let c10 = grid[a100] + (grid[a101] - grid[a100]) * self.fx;
        let c11 = grid[a110] + (grid[a111] - grid[a110]) * self.fx;
        let c0 = c00 + (c01 - c00) * self.fy;
        let c1 = c10 + (c11 - c10) * self.fy;
        c0 + (c1 - c0) * self.fz
    }
}

impl<'a> DepthGrid<'a> {
    fn new(zc: &'a [f32], w: usize, h: usize, nz: usize, cell: usize, sigma_cells: f64, weight: Option<&'a [f32]>) -> DepthGrid<'a> {
        let gh = h.div_ceil(cell);
        let gw = w.div_ceil(cell);
        let inv_cell = 1.0 / cell as f32;
        let max_x = (gw - 1) as f32;
        let mut x0 = Vec::with_capacity(w);
        let mut x1 = Vec::with_capacity(w);
        let mut fx = Vec::with_capacity(w);
        for i in 0..w {
            let xc = ((i as f32 + 0.5) * inv_cell - 0.5).clamp(0.0, max_x);
            let a = xc.floor() as usize;
            x0.push(a);
            x1.push((a + 1).min(gw - 1));
            fx.push(xc - a as f32);
        }
        DepthGrid { w, h, nz, gw, gh, cell, zc, weight, kz: gaussian_kernel(0.7), kxy: gaussian_kernel(sigma_cells), x0, x1, fx }
    }

    fn mean_many<const K: usize>(&self, vals: [&[f32]; K]) -> [Vec<f32>; K] {
        let grid_len = self.nz * self.gh * self.gw;
        if grid_len == 0 {
            return vals.map(<[f32]>::to_vec);
        }
        let density = self.density(grid_len);
        let per_group = (GRID_BUFFER_FLOATS / (2 * grid_len)).clamp(1, K.max(1));
        let mut means = vals.chunks(per_group).flat_map(|group| {
            let channels: Vec<Option<&[f32]>> = group.iter().copied().map(Some).collect();
            let blurred = self.splat_blurred(&channels, grid_len);
            self.slice_div(&blurred, &density, group)
        });
        std::array::from_fn(|_| means.next().unwrap_or_default())
    }

    fn density(&self, grid_len: usize) -> Vec<f32> {
        let grid = self.splat_blurred(&[None], grid_len);
        let mut out = vec![0.0f32; self.w * self.h];
        out.par_chunks_mut(self.w.max(1)).enumerate().for_each(|(j, row)| {
            let rows = self.rows(j);
            for (i, slot) in row.iter_mut().enumerate() {
                *slot = self.corners(&rows, j * self.w + i, i).blend(&grid);
            }
        });
        out
    }

    fn splat_blurred(&self, channels: &[Option<&[f32]>], grid_len: usize) -> Vec<f32> {
        let mut splat = vec![0.0f32; channels.len() * grid_len];
        self.splat_into(channels, &mut splat);
        let mut blurred = vec![0.0f32; channels.len() * grid_len];
        self.blur_3d_into(channels.len(), &splat, &mut blurred);
        blurred
    }

    fn splat_into(&self, channels: &[Option<&[f32]>], bands: &mut [f32]) {
        let gw = self.gw;
        let band = self.nz * gw;
        let top_z = self.nz - 2;
        let (w, h, cell) = (self.w, self.h, self.cell);
        bands.par_chunks_mut(channels.len() * band).enumerate().for_each_init(
            || vec![SplatTap::default(); cell * w],
            |taps, (gy, group)| {
                let lo = gy * cell * w;
                let hi = ((gy * cell + cell).min(h)) * w;
                let taps = &mut taps[..hi - lo];
                for (offset, tap) in taps.iter_mut().enumerate() {
                    let idx = lo + offset;
                    let z = self.zc[idx];
                    let k0 = (z.floor() as usize).min(top_z);
                    let fr = (z - k0 as f32).clamp(0.0, 1.0);
                    let wt = self.weight.map_or(1.0, |wts| wts[idx]);
                    *tap = SplatTap { at: k0 * gw + (offset % w) / cell, w0: (1.0 - fr) * wt, w1: fr * wt };
                }
                for (dst, channel) in group.chunks_exact_mut(band).zip(channels) {
                    match channel {
                        None => {
                            for tap in taps.iter() {
                                dst[tap.at] += tap.w0;
                                dst[tap.at + gw] += tap.w1;
                            }
                        }
                        Some(val) => {
                            for (tap, &x) in taps.iter().zip(&val[lo..hi]) {
                                dst[tap.at] += tap.w0 * x;
                                dst[tap.at + gw] += tap.w1 * x;
                            }
                        }
                    }
                }
            },
        );
    }

    fn blur_3d_into(&self, channels: usize, bands: &[f32], out: &mut [f32]) {
        let (gw, gh, nz) = (self.gw, self.gh, self.nz);
        let cells = gh * gw;
        let rz = self.kz.len() as isize / 2;
        let nzm1 = nz as isize - 1;
        out.par_chunks_mut(cells).enumerate().for_each_init(
            || (vec![0.0f32; cells], vec![0.0f32; cells]),
            |(z_slice, tmp), (plane, dst)| {
                let (channel, z) = (plane / nz, plane % nz);
                z_slice.fill(0.0);
                for (t, &wt) in self.kz.iter().enumerate() {
                    let sz = (z as isize + t as isize - rz).clamp(0, nzm1) as usize;
                    for gy in 0..gh {
                        let src = &bands[((gy * channels + channel) * nz + sz) * gw..][..gw];
                        let d_row = &mut z_slice[gy * gw..][..gw];
                        for (d, &s) in d_row.iter_mut().zip(src) {
                            *d += wt * s;
                        }
                    }
                }
                gaussian_blur_with_kernel_serial(z_slice, gw, gh, &self.kxy, tmp, dst);
            },
        );
    }

    fn rows(&self, j: usize) -> CellRows {
        let max_y = (self.gh - 1) as f32;
        let inv_cell = 1.0 / self.cell as f32;
        let yc = ((j as f32 + 0.5) * inv_cell - 0.5).clamp(0.0, max_y);
        let y0 = yc.floor() as usize;
        let y1 = (y0 + 1).min(self.gh - 1);
        CellRows { y0_off: y0 * self.gw, y1_off: y1 * self.gw, fy: yc - y0 as f32 }
    }

    fn corners(&self, rows: &CellRows, idx: usize, i: usize) -> Corners {
        let cells = self.gh * self.gw;
        let zc = self.zc[idx].clamp(0.0, (self.nz - 1) as f32);
        let z0 = zc.floor() as usize;
        let z1 = (z0 + 1).min(self.nz - 1);
        let (z0_off, z1_off) = (z0 * cells, z1 * cells);
        let (x0, x1) = (self.x0[i], self.x1[i]);
        let (y0_off, y1_off) = (rows.y0_off, rows.y1_off);
        Corners {
            at: [
                z0_off + y0_off + x0,
                z0_off + y0_off + x1,
                z0_off + y1_off + x0,
                z0_off + y1_off + x1,
                z1_off + y0_off + x0,
                z1_off + y0_off + x1,
                z1_off + y1_off + x0,
                z1_off + y1_off + x1,
            ],
            fx: self.fx[i],
            fy: rows.fy,
            fz: zc - z0 as f32,
        }
    }

    fn slice_div(&self, grid: &[f32], density: &[f32], vals: &[&[f32]]) -> Vec<Vec<f32>> {
        let w = self.w;
        let grid_len = self.nz * self.gh * self.gw;
        let mut outs: Vec<Vec<f32>> = vals.iter().map(|_| vec![0.0f32; w * self.h]).collect();
        let mut rows: Vec<Vec<&mut [f32]>> = (0..self.h).map(|_| Vec::with_capacity(vals.len())).collect();
        for out in &mut outs {
            for (row, chunk) in rows.iter_mut().zip(out.chunks_mut(w.max(1))) {
                row.push(chunk);
            }
        }
        rows.into_par_iter().enumerate().for_each(|(j, mut dst)| {
            let cell_rows = self.rows(j);
            for i in 0..w {
                let idx = j * w + i;
                let d = density[idx];
                if d <= 1e-4 {
                    for (row, val) in dst.iter_mut().zip(vals) {
                        row[i] = val[idx];
                    }
                    continue;
                }
                let inv_d = 1.0 / d;
                let corners = self.corners(&cell_rows, idx, i);
                for (row, mean) in dst.iter_mut().zip(grid.chunks_exact(grid_len)) {
                    row[i] = corners.blend(mean) * inv_d;
                }
            }
        });
        outs
    }
}

fn surface_normals(log_z_smooth: &[f32], w: usize, h: usize, f_px: f32) -> (Vec<f32>, Vec<f32>, Vec<f32>, Vec<f32>) {
    let ln10 = std::f32::consts::LN_10;
    let cx = (w.saturating_sub(1)) as f32 * 0.5;
    let cy = (h.saturating_sub(1)) as f32 * 0.5;
    let mut nx = vec![0.0f32; w * h];
    let mut ny = vec![0.0f32; w * h];
    let mut nz = vec![0.0f32; w * h];
    let mut facing = vec![0.0f32; w * h];
    for j in 0..h {
        let y_ray = j as f32 - cy;
        let y0 = j.saturating_sub(1);
        let y1 = (j + 1).min(h - 1);
        let dy_s = if j == 0 || j + 1 == h { 1.0 } else { 0.5 };
        for i in 0..w {
            let x_ray = i as f32 - cx;
            let x0 = i.saturating_sub(1);
            let x1 = (i + 1).min(w - 1);
            let dx_s = if i == 0 || i + 1 == w { 1.0 } else { 0.5 };
            let px = (log_z_smooth[j * w + x1] - log_z_smooth[j * w + x0]) * (ln10 * dx_s);
            let py = (log_z_smooth[y1 * w + i] - log_z_smooth[y0 * w + i]) * (ln10 * dy_s);
            let a = f_px * px;
            let b = f_px * py;
            let c = -(1.0 + x_ray * px + y_ray * py);
            let inv_len = 1.0 / (a * a + b * b + c * c + 1e-12).sqrt();
            let view_len = (x_ray * x_ray + y_ray * y_ray + f_px * f_px).sqrt() / f_px;
            let idx = j * w + i;
            nx[idx] = a * inv_len;
            ny[idx] = b * inv_len;
            nz[idx] = c * inv_len;
            facing[idx] = (inv_len / view_len).clamp(0.0, 1.0);
        }
    }
    (nx, ny, nz, facing)
}

fn estimate_up(nx: &[f32], ny: &[f32], nz: &[f32], weight: &[f32]) -> [f32; 3] {
    let level_up = [0.0f32, -1.0, 0.0];
    let mut up = level_up;
    let total = weight.len().max(1) as f64;
    for cone_cos in [0.80f32, 0.88, 0.94, 0.97, 0.985] {
        let mut sx = 0.0f64;
        let mut sy = 0.0f64;
        let mut sz = 0.0f64;
        let mut cnt = 0usize;
        for i in 0..weight.len() {
            if weight[i] > 0.5 && (nx[i] * up[0] + ny[i] * up[1] + nz[i] * up[2]) > cone_cos {
                sx += f64::from(nx[i]);
                sy += f64::from(ny[i]);
                sz += f64::from(nz[i]);
                cnt += 1;
            }
        }
        if (cnt as f64 / total) < 0.01 {
            break;
        }
        let inv = 1.0 / (cnt as f64);
        let mut v = [(sx * inv) as f32, (sy * inv) as f32, (sz * inv) as f32];
        let norm = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
        v = [v[0] / norm, v[1] / norm, v[2] / norm];
        up = v;
    }
    let tilt = (-up[1]).clamp(-1.0, 1.0).acos().to_degrees();
    if tilt > 25.0 { level_up } else { up }
}

fn skyline_horizon(up_vec: [f32; 3], sky: &[f32], log_z: &[f32], w: usize, h: usize, lz_far: f32, f_px: f32) -> [f32; 3] {
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let mut valid_cols = 0usize;
    for col in 0..w {
        let mut top = None;
        for row in 0..h {
            if sky[row * w + col] < 0.5 {
                top = Some(row);
                break;
            }
        }
        let Some(t) = top else { continue };
        if t <= 3 || t + 12 >= h {
            continue;
        }
        valid_cols += 1;
        let below = (t + 6).min(h - 1);
        if log_z[below * w + col] >= lz_far {
            xs.push(col as f64 - cx);
            ys.push(t as f64 - cy);
        }
    }
    if (valid_cols as f64) < 0.15 * w as f64 || (xs.len() as f64) < 0.15 * w as f64 {
        return up_vec;
    }
    let mut keep = vec![true; xs.len()];
    let mut slope = 0.0f64;
    let mut offset = 0.0f64;
    let mut residuals = vec![0.0f32; xs.len()];
    for _ in 0..3 {
        let (mut mx, mut my, mut cnt) = (0.0, 0.0, 0.0);
        for i in 0..xs.len() {
            if keep[i] {
                mx += xs[i];
                my += ys[i];
                cnt += 1.0;
            }
        }
        if cnt < 2.0 {
            break;
        }
        mx /= cnt;
        my /= cnt;
        let (mut sxx, mut sxy) = (0.0, 0.0);
        for i in 0..xs.len() {
            if keep[i] {
                let dx = xs[i] - mx;
                sxx += dx * dx;
                sxy += dx * (ys[i] - my);
            }
        }
        slope = if sxx > 1e-9 { sxy / sxx } else { 0.0 };
        offset = my - slope * mx;
        let mut kept_res = Vec::with_capacity(xs.len());
        for i in 0..xs.len() {
            let r = (ys[i] - (offset + slope * xs[i])) as f32;
            residuals[i] = r;
            if keep[i] {
                kept_res.push(r);
            }
        }
        let centre = percentile_f32(&kept_res, 50.0);
        let abs_dev: Vec<f32> = kept_res.iter().map(|&v| (v - centre).abs()).collect();
        let spread = 1.4826 * percentile_f32(&abs_dev, 50.0) + 0.5;
        let trimmed: Vec<bool> = residuals.iter().map(|&r| (r - centre).abs() < 2.5 * spread).collect();
        if (trimmed.iter().filter(|&&b| b).count() as f64) < 0.5 * xs.len() as f64 {
            break;
        }
        keep = trimmed;
    }
    let straight = f64::from(percentile_f32(&residuals, 90.0) - percentile_f32(&residuals, 10.0)) < 0.025 * h as f64;
    if straight && (xs.len() as f64) > 0.45 * w as f64 {
        let mut seen = [slope as f32, -1.0, (offset / f64::from(f_px)) as f32];
        let n = (seen[0] * seen[0] + seen[1] * seen[1] + seen[2] * seen[2]).sqrt().max(1e-6);
        seen = [seen[0] / n, seen[1] / n, seen[2] / n];
        if (-seen[1]).clamp(-1.0, 1.0).acos().to_degrees() <= 25.0 {
            return seen;
        }
    }
    let heights: Vec<f32> = xs
        .iter()
        .zip(&ys)
        .map(|(&x, &y)| ((x as f32 * up_vec[0] + y as f32 * up_vec[1]) / f_px) + up_vec[2])
        .collect();
    let lowest = percentile_f32(&heights, 10.0);
    if lowest >= 0.0 {
        return up_vec;
    }
    let mut bounded = [up_vec[0], up_vec[1], up_vec[2] - lowest];
    let n = (bounded[0] * bounded[0] + bounded[1] * bounded[1] + bounded[2] * bounded[2]).sqrt().max(1e-6);
    bounded = [bounded[0] / n, bounded[1] / n, bounded[2] / n];
    bounded
}

fn solve_linear(mut a: Vec<f64>, mut b: Vec<f64>, n: usize) -> Option<Vec<f64>> {
    for i in 0..n {
        let mut piv = i;
        let mut best = a[i * n + i].abs();
        for r in (i + 1)..n {
            let v = a[r * n + i].abs();
            if v > best {
                best = v;
                piv = r;
            }
        }
        if best < 1e-12 {
            return None;
        }
        if piv != i {
            for c in i..n {
                a.swap(i * n + c, piv * n + c);
            }
            b.swap(i, piv);
        }
        let diag = a[i * n + i];
        for r in (i + 1)..n {
            let factor = a[r * n + i] / diag;
            for c in i..n {
                a[r * n + c] -= factor * a[i * n + c];
            }
            b[r] -= factor * b[i];
        }
    }
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let mut sum = b[i];
        for c in (i + 1)..n {
            sum -= a[i * n + c] * x[c];
        }
        x[i] = sum / a[i * n + i];
    }
    Some(x)
}

fn fit_wls_sparse(dense: &[Vec<f64>], mat_idx: Option<&[u8]>, y: &[f64], wts: &[f64]) -> (Vec<f64>, Vec<f64>) {
    let d = dense.len();
    let m = if mat_idx.is_some() { 8 } else { 0 };
    let p = d + m;
    let n = y.len();
    const CHUNK: usize = 4096;
    let n_chunks = n.div_ceil(CHUNK);
    let (mut ata, aty) = (0..n_chunks)
        .into_par_iter()
        .fold(
            || (vec![0.0f64; p * p], vec![0.0f64; p]),
            |(mut ata, mut aty), ci| {
                let lo = ci * CHUNK;
                let hi = (lo + CHUNK).min(n);
                for k in lo..hi {
                    let wk = wts[k];
                    let yk = y[k];
                    let wy = wk * yk;
                    for i in 0..d {
                        let di = dense[i][k];
                        let wdi = wk * di;
                        aty[i] += wy * di;
                        for j in i..d {
                            ata[i * p + j] += wdi * dense[j][k];
                        }
                    }
                    if let Some(mi) = mat_idx {
                        let cls = usize::from(mi[k]);
                        if cls > 0 {
                            let c = d + cls - 1;
                            aty[c] += wy;
                            ata[c * p + c] += wk;
                            for i in 0..d {
                                ata[i * p + c] += wk * dense[i][k];
                            }
                        }
                    }
                }
                (ata, aty)
            },
        )
        .reduce(
            || (vec![0.0f64; p * p], vec![0.0f64; p]),
            |(mut a1, mut y1), (a2, y2)| {
                for (dst, src) in a1.iter_mut().zip(a2) {
                    *dst += src;
                }
                for (dst, src) in y1.iter_mut().zip(y2) {
                    *dst += src;
                }
                (a1, y1)
            },
        );
    for i in 0..p {
        ata[i * p + i] += 1e-8;
        for j in (i + 1)..p {
            ata[j * p + i] = ata[i * p + j];
        }
    }
    let coef = solve_linear(ata, aty, p).unwrap_or_else(|| vec![0.0; p]);
    let mut res = vec![0.0f64; n];
    res.par_chunks_mut(CHUNK).enumerate().for_each(|(ci, chunk)| {
        let lo = ci * CHUNK;
        for (offset, slot) in chunk.iter_mut().enumerate() {
            let k = lo + offset;
            let mut pred = 0.0;
            for i in 0..d {
                pred += coef[i] * dense[i][k];
            }
            if let Some(mi) = mat_idx {
                let cls = usize::from(mi[k]);
                if cls > 0 {
                    pred += coef[d + cls - 1];
                }
            }
            *slot = y[k] - pred;
        }
    });
    (coef, res)
}

fn fit_light(
    normals: [&[f32]; 3],
    shading: &[f32],
    weight: &[f32],
    nuisance: &[&[f32]],
    mat_cls: Option<&[u8]>,
    w: usize,
    h: usize,
) -> ([f32; 3], f32) {
    let step = (((w * h) as f64 / 90_000.0).sqrt().round() as usize).max(1);
    let mut idxs = Vec::new();
    for j in (step / 2..h).step_by(step) {
        for i in (step / 2..w).step_by(step) {
            let at = j * w + i;
            if weight[at] > 0.05 {
                idxs.push(at);
            }
        }
    }
    if idxs.len() < 1500 {
        return ([0.0; 3], 0.0);
    }
    let wt: Vec<f64> = idxs.iter().map(|&k| f64::from(weight[k])).collect();
    let y: Vec<f64> = idxs.iter().map(|&k| f64::from(shading[k])).collect();
    let mat_sub: Option<Vec<u8>> = mat_cls.map(|mc| idxs.iter().map(|&k| mc[k]).collect());
    let mut base: Vec<Vec<f64>> = Vec::with_capacity(1 + nuisance.len());
    base.push(vec![1.0; idxs.len()]);
    for col in nuisance {
        base.push(idxs.iter().map(|&k| f64::from(col[k])).collect());
    }
    let mut full = base.clone();
    for n_col in normals {
        full.push(idxs.iter().map(|&k| f64::from(n_col[k])).collect());
    }
    let mut robust = wt.clone();
    let mut coef = vec![0.0; full.len() + if mat_sub.is_some() { 8 } else { 0 }];
    let mut res = vec![0.0; idxs.len()];
    for _ in 0..3 {
        let (c, r) = fit_wls_sparse(&full, mat_sub.as_deref(), &y, &robust);
        coef = c;
        res = r;
        let abs_r: Vec<f32> = res.iter().map(|&v| v.abs() as f32).collect();
        let scale = 1.4826 * f64::from(percentile_f32(&abs_r, 50.0)) + 1e-3;
        for k in 0..idxs.len() {
            robust[k] = wt[k] / (res[k].abs() / (1.5 * scale)).max(1.0);
        }
    }
    let (_, res_base) = fit_wls_sparse(&base, mat_sub.as_deref(), &y, &robust);
    let ss_full: f64 = robust.iter().zip(&res).map(|(&w, &r)| w * r * r).sum();
    let ss_base: f64 = robust.iter().zip(&res_base).map(|(&w, &r)| w * r * r).sum();
    let r2 = (1.0 - ss_full / ss_base.max(1e-9)).clamp(0.0, 1.0) as f32;
    let b0 = base.len();
    ([coef[b0] as f32, coef[b0 + 1] as f32, coef[b0 + 2] as f32], r2)
}

struct OcclusionDir {
    dy: isize,
    dx: isize,
    share: f32,
    angular: f32,
    limit: f32,
    limit_hi: f32,
}

fn contact_occlusion(log_z_smooth: &[f32], w: usize, h: usize, f_px: f32) -> Vec<f32> {
    let short = w.min(h) as f32;
    let disp: Vec<f32> = log_z_smooth.par_iter().map(|&lz| 10.0f32.powf(-lz)).collect();
    let radii = [0.005f32, 0.012, 0.028].map(|fr| ((short * fr).round() as isize).max(2));
    let shares = [0.25f32, 0.35, 0.40];
    let mut dirs = Vec::with_capacity(12);
    let mut max_r = 0usize;
    for (&r, &share) in radii.iter().zip(&shares) {
        let diag = ((r as f32 / std::f32::consts::SQRT_2).round() as isize).max(1);
        let diag_reach = diag as f32 * std::f32::consts::SQRT_2;
        max_r = max_r.max(r as usize).max(diag as usize);
        for (dy, dx, reach) in [(0, r, r as f32), (r, 0, r as f32), (diag, diag, diag_reach), (diag, -diag, diag_reach)] {
            let angular = reach / f_px;
            let limit = 2.5 * angular + 0.002;
            dirs.push(OcclusionDir { dy, dx, share, angular, limit, limit_hi: 1.6 * limit });
        }
    }
    let mut crease = vec![0.0f32; w * h];
    let total = shares.iter().sum::<f32>() * 4.0;
    let h_m1 = (h - 1) as isize;
    let w_m1 = (w - 1) as isize;
    let has_interior = w > 2 * max_r;
    crease.par_chunks_mut(w.max(1)).enumerate().for_each_init(
        || vec![0.0f32; w],
        |inv_row, (j, row)| {
            let j_i = j as isize;
            let disp_row = &disp[j * w..][..w];
            for (dst, &d) in inv_row.iter_mut().zip(disp_row) {
                *dst = 1.0 / d.max(1e-6);
            }
            let clamped = |i_range: std::ops::Range<usize>, row: &mut [f32]| {
                for i in i_range {
                    let i_i = i as isize;
                    let inv = inv_row[i];
                    let mut acc = 0.0f32;
                    for d in &dirs {
                        let y1 = (j_i + d.dy).clamp(0, h_m1) as usize;
                        let x1 = (i_i + d.dx).clamp(0, w_m1) as usize;
                        let y2 = (j_i - d.dy).clamp(0, h_m1) as usize;
                        let x2 = (i_i - d.dx).clamp(0, w_m1) as usize;
                        let ahead = disp[y1 * w + x1] * inv - 1.0;
                        let behind = disp[y2 * w + x2] * inv - 1.0;
                        let cont = (1.0 - smoothstep(ahead.abs(), d.limit, d.limit_hi)) * (1.0 - smoothstep(behind.abs(), d.limit, d.limit_hi));
                        let fold = (0.5 * (ahead + behind) / d.angular - 0.12).max(0.0);
                        acc += d.share * cont * fold;
                    }
                    row[i] = acc / total;
                }
            };
            if !has_interior || j < max_r || j + max_r >= h {
                clamped(0..w, row);
                return;
            }
            let mid_end = w - max_r;
            clamped(0..max_r, row);
            clamped(mid_end..w, row);
            let mid_len = mid_end - max_r;
            let mid_row = &mut row[max_r..mid_end];
            let mid_inv = &inv_row[max_r..mid_end];
            for d in &dirs {
                let y1 = (j_i + d.dy) as usize;
                let y2 = (j_i - d.dy) as usize;
                let x1_start = (max_r as isize + d.dx) as usize;
                let x2_start = (max_r as isize - d.dx) as usize;
                let s1 = &disp[y1 * w + x1_start..][..mid_len];
                let s2 = &disp[y2 * w + x2_start..][..mid_len];
                for i in 0..mid_len {
                    let inv = mid_inv[i];
                    let ahead = s1[i] * inv - 1.0;
                    let behind = s2[i] * inv - 1.0;
                    let cont = (1.0 - smoothstep(ahead.abs(), d.limit, d.limit_hi)) * (1.0 - smoothstep(behind.abs(), d.limit, d.limit_hi));
                    let fold = (0.5 * (ahead + behind) / d.angular - 0.12).max(0.0);
                    mid_row[i] += d.share * cont * fold;
                }
            }
            for slot in mid_row {
                *slot /= total;
            }
        },
    );
    crease
}

fn edge_supported(mask: &[f32], sky: &[f32], g1: &[f32], g2: &[f32], w: usize, h: usize) -> Vec<f32> {
    let short = w.min(h) as f32;
    let k = ((short / 330.0).round() as usize).max(1);
    let lw = (w / k).max(8);
    let lh = (h / k).max(8);
    let sigma = f64::from((0.009 * short / k as f32).max(1.5));
    let sky_lo = resize_box(sky, w, h, lw, lh);
    let land_lo: Vec<f32> = sky_lo.par_iter().map(|&s| 1.0 - s).collect();
    let across = |g_full: &[f32]| {
        let g = resize_box(g_full, w, h, lw, lh);
        let sg: Vec<f32> = sky_lo.par_iter().zip(g.par_iter()).map(|(&s, &v)| s * v).collect();
        let lg: Vec<f32> = land_lo.par_iter().zip(g.par_iter()).map(|(&l, &v)| l * v).collect();
        rayon::join(|| gaussian_blur_nearest(&sg, lw, lh, sigma), || gaussian_blur_nearest(&lg, lw, lh, sigma))
    };
    let ((sky_n, land_n), ((across_1, across_2), wide_lo)) = rayon::join(
        || rayon::join(|| gaussian_blur_nearest(&sky_lo, lw, lh, sigma), || gaussian_blur_nearest(&land_lo, lw, lh, sigma)),
        || rayon::join(|| rayon::join(|| across(g1), || across(g2)), || gaussian_blur_nearest(&resize_box(mask, w, h, lw, lh), lw, lh, sigma * 3.5)),
    );
    let support_lo: Vec<f32> = (0..lw * lh)
        .into_par_iter()
        .map(|i| {
            let mut contrast_sq = 0.0f32;
            for ((bsg, blg), cw) in [(&across_1, 1.0f32), (&across_2, 1.5f32)] {
                let across = bsg[i] / sky_n[i].max(1e-4) - blg[i] / land_n[i].max(1e-4);
                let w_across = cw * across;
                contrast_sq += w_across * w_across;
            }
            if sky_n[i].min(land_n[i]) > 0.02 {
                smoothstep(contrast_sq.sqrt(), 0.25, 1.0)
            } else {
                1.0
            }
        })
        .collect();
    let (support, wide) = rayon::join(
        || resize_bilinear(&gaussian_blur_nearest(&support_lo, lw, lh, sigma * 0.5), lw, lh, w, h),
        || resize_bilinear(&wide_lo, lw, lh, w, h),
    );
    (0..w * h).into_par_iter().map(|i| wide[i] + support[i] * (mask[i] - wide[i])).collect()
}

fn srgb_red_blue(rgb: &[[f32; 3]]) -> (Vec<f32>, Vec<f32>) {
    let (mut view_r, mut view_b) = (vec![0.0f32; rgb.len()], vec![0.0f32; rgb.len()]);
    view_r
        .par_iter_mut()
        .zip(view_b.par_iter_mut())
        .zip(rgb.par_iter())
        .for_each(|((vr, vb), &raw)| {
            let p = raw.map(|v| v.max(0.0));
            *vr = (REC2020_TO_SRGB[0][0] * p[0] + REC2020_TO_SRGB[0][1] * p[1] + REC2020_TO_SRGB[0][2] * p[2]).max(0.0);
            *vb = (REC2020_TO_SRGB[2][0] * p[0] + REC2020_TO_SRGB[2][1] * p[1] + REC2020_TO_SRGB[2][2] * p[2]).max(0.0);
        });
    (view_r, view_b)
}

fn weighted_means(geo_weight: &[f32], facing: &[f32], sky_facing: &[f32], normals: [&[f32]; 3]) -> (f32, f32, [f32; 3]) {
    let len = geo_weight.len();
    let mut wsum = 1e-6f64;
    let (mut f_sum, mut u_sum, mut nx_m, mut ny_m, mut nz_m) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for i in 0..len {
        let gw = f64::from(geo_weight[i]);
        wsum += gw;
        f_sum += gw * f64::from(facing[i]);
        u_sum += gw * f64::from(sky_facing[i]);
        nx_m += gw * f64::from(normals[0][i]);
        ny_m += gw * f64::from(normals[1][i]);
        nz_m += gw * f64::from(normals[2][i]);
    }
    let facing_mean = (f_sum / wsum) as f32;
    let up_mean = (u_sum / wsum) as f32;
    let n_mean = [(nx_m / wsum) as f32, (ny_m / wsum) as f32, (nz_m / wsum) as f32];
    (facing_mean, up_mean, n_mean)
}

fn log_rgb(rgb: &[[f32; 3]]) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
    let (mut r_log, mut g_log, mut b_log) = (vec![0.0f32; rgb.len()], vec![0.0f32; rgb.len()], vec![0.0f32; rgb.len()]);
    r_log
        .par_iter_mut()
        .zip(g_log.par_iter_mut())
        .zip(b_log.par_iter_mut())
        .zip(rgb.par_iter())
        .for_each(|(((rl, gl), bl), &raw)| {
            let p = raw.map(|v| v.max(0.0));
            *rl = (p[0] + 0.01).log2();
            *gl = (p[1] + 0.01).log2();
            *bl = (p[2] + 0.01).log2();
        });
    (r_log, g_log, b_log)
}

fn edge_calm_of(log_z_plane: &[f32], w: usize, h: usize) -> Vec<f32> {
    let (rmin5, rmax5) = min_max_filter(log_z_plane, w, h, 2);
    rmax5.par_iter().zip(rmin5.par_iter()).map(|(&hi, &lo)| 1.0 - smoothstep(hi - lo, 0.06, 0.28)).collect()
}

fn relief_of(log_z_plane: &[f32], w: usize, h: usize, span_r: usize) -> Vec<f32> {
    let (rmin_w, rmax_w) = min_max_filter(log_z_plane, w, h, span_r);
    let relief_raw: Vec<f32> = rmax_w.par_iter().zip(rmin_w.par_iter()).map(|(&hi, &lo)| hi - lo).collect();
    drop(rmin_w);
    drop(rmax_w);
    gaussian_blur_nearest(&relief_raw, w, h, (2 * span_r + 1) as f64 / 3.0)
}

fn clear_sky(red_f: &[f32], blue_f: &[f32], sky: &[f32]) -> (Vec<f32>, f32, f32) {
    let len = sky.len();
    let mut clear_blue = vec![0.0f32; len];
    let mut open_sky_sum = 0.0f64;
    let mut clear_sky_sum = 0.0f64;
    for i in 0..len {
        let bs = (blue_f[i] - red_f[i]) / (blue_f[i] + red_f[i] + 1e-4);
        let cb = smoothstep(bs, 0.12, 0.42);
        clear_blue[i] = cb;
        if sky[i] > 0.5 {
            let sw_px = f64::from(sky[i]);
            open_sky_sum += sw_px;
            clear_sky_sum += f64::from(cb) * sw_px;
        }
    }
    let sky_seen = (open_sky_sum / len as f64) as f32;
    let clear_fraction = (clear_sky_sum / open_sky_sum.max(1.0)) as f32;
    (clear_blue, sky_seen, clear_fraction)
}

struct Planes<'a> {
    w: usize,
    h: usize,
    f_px: f32,
    nz: usize,
    coarse_cell: usize,
    rgb: &'a [[f32; 3]],
    luma: &'a [f32],
    log_l: &'a [f32],
    sky: &'a [f32],
    u: &'a [f32],
    log_z: &'a [f32],
    zc: &'a [f32],
    geo_weight: &'a [f32],
    mean_coarse: &'a [f32],
    lz_mid: f32,
    lz_far: f32,
    span: f32,
}

struct Lighting {
    nx_s: Vec<f32>,
    ny_s: Vec<f32>,
    nz_s: Vec<f32>,
    facing: Vec<f32>,
    sky_facing: Vec<f32>,
    up_vec: [f32; 3],
    facing_mean: f32,
    up_mean: f32,
    n_mean: [f32; 3],
    b_light: [f32; 3],
    fit_trust: f32,
}

struct OpenSky {
    air_rgb: [f32; 3],
    p75: f32,
    sky_gap: f32,
    night_gate: f32,
    supported_sky: Vec<f32>,
}

impl Planes<'_> {
    fn light(&self, log_z_smooth: &[f32], shadow_guard: &[f32]) -> Lighting {
        let Planes { w, h, f_px, nz, coarse_cell, rgb, log_l, sky, log_z, zc, geo_weight, mean_coarse, lz_mid, lz_far, span, .. } = *self;
        let len = w * h;
        let (nx, ny, nzc, facing_px) = surface_normals(log_z_smooth, w, h, f_px);
        let light_w: Vec<f32> = geo_weight.par_iter().map(|&g| g + 1e-3).collect();
        let (r_log, g_log, b_log) = log_rgb(rgb);
        let (up_vec, ([nx_s, ny_s, nz_s, facing_raw, pl_r, pl_g, pl_b], [wide_nx, wide_ny, wide_nz, wide_l])) = rayon::join(
            || skyline_horizon(estimate_up(&nx, &ny, &nzc, geo_weight), sky, log_z, w, h, lz_far, f_px),
            || {
                rayon::join(
                    || DepthGrid::new(zc, w, h, nz, coarse_cell, 1.6, Some(&light_w)).mean_many([&nx, &ny, &nzc, &facing_px, &r_log, &g_log, &b_log]),
                    || DepthGrid::new(zc, w, h, nz, coarse_cell * 3, 1.6, Some(&light_w)).mean_many([&nx, &ny, &nzc, log_l]),
                )
            },
        );
        drop(r_log);
        drop(g_log);
        drop(b_log);
        drop(facing_px);
        drop(light_w);
        drop(nx);
        drop(ny);
        drop(nzc);
        let facing: Vec<f32> = facing_raw.into_iter().map(|v| v.clamp(0.0, 1.0)).collect();
        let sky_facing: Vec<f32> = (0..len)
            .into_par_iter()
            .map(|i| (nx_s[i] * up_vec[0] + ny_s[i] * up_vec[1] + nz_s[i] * up_vec[2]).clamp(-1.0, 1.0))
            .collect();

        let ((facing_mean, up_mean, n_mean), (b_light, fit_trust)) = rayon::join(
            || weighted_means(geo_weight, &facing, &sky_facing, [&nx_s, &ny_s, &nz_s]),
            || {
            let fit_weight: Vec<f32> = geo_weight.par_iter().zip(shadow_guard.par_iter()).map(|(&g, &s)| g * s).collect();
            let d_nx: Vec<f32> = nx_s.par_iter().zip(wide_nx.par_iter()).map(|(&a, &b)| a - b).collect();
            let d_ny: Vec<f32> = ny_s.par_iter().zip(wide_ny.par_iter()).map(|(&a, &b)| a - b).collect();
            let d_nz: Vec<f32> = nz_s.par_iter().zip(wide_nz.par_iter()).map(|(&a, &b)| a - b).collect();
            let d_l: Vec<f32> = mean_coarse.par_iter().zip(wide_l.par_iter()).map(|(&a, &b)| a - b).collect();

            let rg: Vec<f32> = pl_r.par_iter().zip(pl_g.par_iter()).map(|(&r, &g)| r - g).collect();
            let bg: Vec<f32> = pl_b.par_iter().zip(pl_g.par_iter()).map(|(&b, &g)| b - g).collect();
            let conf_rg: Vec<f32> = rg.iter().zip(geo_weight).filter(|(_, g)| **g > 0.3).step_by(9).map(|(&v, _)| v).collect();
            let conf_bg: Vec<f32> = bg.iter().zip(geo_weight).filter(|(_, g)| **g > 0.3).step_by(9).map(|(&v, _)| v).collect();
            let mat_cls: Option<Vec<u8>> = if conf_rg.len() > 220 {
                let c_rg = [percentile_f32(&conf_rg, 33.0), percentile_f32(&conf_rg, 66.0)];
                let c_bg = [percentile_f32(&conf_bg, 33.0), percentile_f32(&conf_bg, 66.0)];
                Some(
                    rg.par_iter()
                        .zip(bg.par_iter())
                        .map(|(&r, &b)| {
                            let dr = u8::from(r >= c_rg[0]) + u8::from(r >= c_rg[1]);
                            let db = u8::from(b >= c_bg[0]) + u8::from(b >= c_bg[1]);
                            dr * 3 + db
                        })
                        .collect(),
                )
            } else {
                None
            };
            let cx_f = (w - 1) as f32 * 0.5;
            let cy_f = (h - 1) as f32 * 0.5;
            let inv_hd2 = 4.0 / ((h * h + w * w) as f32);
            let mut rad_sq = vec![0.0f32; len];
            let mut lz_u = vec![0.0f32; len];
            let mut lz_u2 = vec![0.0f32; len];
            rad_sq
                .par_chunks_mut(w)
                .zip(lz_u.par_chunks_mut(w))
                .zip(lz_u2.par_chunks_mut(w))
                .enumerate()
                .for_each(|(j, ((r_rad, r_lu), r_lu2))| {
                    let dy = j as f32 - cy_f;
                    let dy2 = dy * dy;
                    let row_off = j * w;
                    for i in 0..w {
                        let dx = i as f32 - cx_f;
                        r_rad[i] = (dx * dx + dy2) * inv_hd2;
                        let lu = (log_z[row_off + i] - lz_mid) / span;
                        r_lu[i] = lu;
                        r_lu2[i] = lu * lu;
                    }
                });
            let nuisance_refs: [&[f32]; 3] = [&lz_u, &lz_u2, &rad_sq];
            let ((b_scene, r2_scene), (b_relief, r2_relief)) = rayon::join(
                || fit_light([&nx_s, &ny_s, &nz_s], mean_coarse, &fit_weight, &nuisance_refs, mat_cls.as_deref(), w, h),
                || fit_light([&d_nx, &d_ny, &d_nz], &d_l, &fit_weight, &[], None, w, h),
            );
            let sn = (b_scene[0] * b_scene[0] + b_scene[1] * b_scene[1] + b_scene[2] * b_scene[2]).sqrt();
            let rn = (b_relief[0] * b_relief[0] + b_relief[1] * b_relief[1] + b_relief[2] * b_relief[2]).sqrt();
            let sdir = b_scene.map(|v| v / sn.max(1e-6));
            let rdir = b_relief.map(|v| v / rn.max(1e-6));
            let agree = sdir[0] * rdir[0] + sdir[1] * rdir[1] + sdir[2] * rdir[2];
            let sum_dir = [sdir[0] + rdir[0], sdir[1] + rdir[1], sdir[2] + rdir[2]];
            let sum_n = (sum_dir[0] * sum_dir[0] + sum_dir[1] * sum_dir[1] + sum_dir[2] * sum_dir[2]).sqrt().max(1e-6);
            let ldir = sum_dir.map(|v| v / sum_n);
            let b_norm = sn.min(rn);
            let b_light = ldir.map(|v| v * b_norm);
            let fit_trust = smoothstep(r2_scene.min(r2_relief), LIGHT_R2_RANGE[0], LIGHT_R2_RANGE[1]) * smoothstep(agree, 0.5, 0.9);
                (b_light, fit_trust)
            },
        );
        Lighting { nx_s, ny_s, nz_s, facing, sky_facing, up_vec, facing_mean, up_mean, n_mean, b_light, fit_trust }
    }

    fn open_sky(&self, plane_luma: &[f32], sem_sky_high: Option<&[f32]>, g1: &[f32], g2: &[f32]) -> OpenSky {
        let Planes { w, h, rgb, luma, sky, u, log_z, lz_far, .. } = *self;
        let len = w * h;
        let luma_sub: Vec<f32> = luma.iter().step_by(16).copied().collect();
        let p75 = percentile_f32(&luma_sub, 75.0);
        let mut sky_rgb = RAYLEIGH_AIRLIGHT;
        let mut horizon_luma = 1.25 * p75;
        let mut open_rows = Vec::new();
        let mut open_count = 0usize;
        for j in 0..h {
            let mut row_has = false;
            for i in 0..w {
                let idx = j * w + i;
                if sky[idx] > 0.9 && luma[idx] > 0.02 {
                    row_has = true;
                    open_count += 1;
                }
            }
            if row_has {
                open_rows.push(j as f32);
            }
        }
        let min_open = (len / 1800).max(200);
        let mut open_plane_luma = Vec::new();
        if open_count > min_open {
            let cut_row = percentile_f32(&open_rows, 65.0) as usize;
            let (mut lr, mut lg, mut lb, mut lp) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for j in 0..h {
                for i in 0..w {
                    let idx = j * w + i;
                    if sky[idx] > 0.9 && luma[idx] > 0.02 {
                        if idx.is_multiple_of(5) {
                            open_plane_luma.push(plane_luma[idx]);
                        }
                        if j >= cut_row && idx.is_multiple_of(5) {
                            let p = rgb[idx].map(|v| v.max(0.0));
                            lr.push(p[0]);
                            lg.push(p[1]);
                            lb.push(p[2]);
                            lp.push(plane_luma[idx]);
                        }
                    }
                }
            }
            if lr.len() > 100 {
                sky_rgb = unit_luma([percentile_f32(&lr, 50.0), percentile_f32(&lg, 50.0), percentile_f32(&lb, 50.0)]);
                horizon_luma = percentile_f32(&lp, 50.0);
            }
        }
        let s_unit = unit_luma(sky_rgb);
        let r_unit = unit_luma(RAYLEIGH_AIRLIGHT);
        let air_rgb = unit_luma([
            0.30 * s_unit[0] + 0.70 * r_unit[0],
            0.30 * s_unit[1] + 0.70 * r_unit[1],
            0.30 * s_unit[2] + 0.70 * r_unit[2],
        ]);

        let (mut fg_vals, mut bg_vals) = (Vec::new(), Vec::new());
        for i in (0..len).step_by(5) {
            let l2 = luma[i].max(1e-5).log2();
            if u[i] < 0.45 && sky[i] < 0.5 {
                fg_vals.push(l2);
            } else {
                bg_vals.push(l2);
            }
        }
        let fg_p50 = if fg_vals.len() > 100 {
            percentile_f32(&fg_vals, 50.0)
        } else {
            percentile_f32(&bg_vals, 50.0)
        };
        let bg_p50 = if bg_vals.len() > 100 { percentile_f32(&bg_vals, 50.0) } else { fg_p50 };
        let sky_gap = (bg_p50 - fg_p50).clamp(0.0, 4.0);

        let sky_level = if open_plane_luma.len() > 100 { percentile_f32(&open_plane_luma, 50.0) } else { p75 };
        let night_gate = ((sky_level - 0.14 * p75) / (0.20 * p75).max(0.02)).clamp(0.0, 1.0);
        let raw_sky_mask: Vec<f32> = (0..len)
            .into_par_iter()
            .map(|i| {
                let solid = 1.0 - sky[i];
                let haze = smoothstep(log_z[i], lz_far, lz_far + 0.4) * smoothstep(plane_luma[i] / horizon_luma.max(1e-3), 0.55, 0.95);
                let geo_sky = sky[i] + solid * haze;
                match &sem_sky_high {
                    Some(ss) => (0.35 * geo_sky + 0.65 * ss[i]).clamp(0.0, 1.0),
                    None => geo_sky,
                }
            })
            .collect();
        let supported_sky = edge_supported(&raw_sky_mask, sky, g1, g2, w, h);
        OpenSky { air_rgb, p75, sky_gap, night_gate, supported_sky }
    }
}

use super::semantics::{SceneSemantics, SemanticKind, TIER_EMBEDDED, TIER_SAM3};

impl DepthField {
    pub fn build(scene: &Scene, depth: &DepthMap, out_to_norm: [f64; 6]) -> Option<DepthField> {
        DepthField::build_with_semantics(scene, depth, None, out_to_norm)
    }

    pub fn build_with_semantics(
        scene: &Scene,
        depth: &DepthMap,
        semantics: Option<&SceneSemantics>,
        out_to_norm: [f64; 6],
    ) -> Option<DepthField> {
        let sw = scene.region.w;
        let sh = scene.region.h;
        if sw.min(sh) <= 64 || scene.rgb.len() != sw * sh {
            return None;
        }
        let downsampled: Option<Vec<[f32; 3]>>;
        let (w, h, otn) = if sw.max(sh) > DEPTH_FIELD_MAX_EDGE {
            let (tw, th) = if sw >= sh {
                (DEPTH_FIELD_MAX_EDGE, ((sh * DEPTH_FIELD_MAX_EDGE + sw / 2) / sw).max(65))
            } else {
                (((sw * DEPTH_FIELD_MAX_EDGE + sh / 2) / sh).max(65), DEPTH_FIELD_MAX_EDGE)
            };
            downsampled = Some(resize_area(&scene.rgb, Size { w: sw, h: sh }, Size { w: tw, h: th }, std::convert::identity));
            let sx = sw as f64 / tw as f64;
            let sy = sh as f64 / th as f64;
            (
                tw,
                th,
                [
                    out_to_norm[0] * sx,
                    out_to_norm[1] * sy,
                    out_to_norm[2],
                    out_to_norm[3] * sx,
                    out_to_norm[4] * sy,
                    out_to_norm[5],
                ],
            )
        } else {
            downsampled = None;
            (sw, sh, out_to_norm)
        };
        let rgb: &[[f32; 3]] = downsampled.as_deref().unwrap_or(&scene.rgb);
        let short = w.min(h) as f32;
        let (depth_m, f_px) = depth.resample(w, h, otn);

        let len = w * h;
        let mut luma = vec![0.0f32; len];
        let mut log_l = vec![0.0f32; len];
        let mut g1 = vec![0.0f32; len];
        let mut g2 = vec![0.0f32; len];
        luma.par_iter_mut()
            .zip(log_l.par_iter_mut())
            .zip(g1.par_iter_mut())
            .zip(g2.par_iter_mut())
            .zip(rgb.par_iter())
            .for_each(|((((ly, ll), c1), c2), &raw)| {
                let p = raw.map(|v| v.max(0.0));
                let y = luma2020(p);
                *ly = y;
                *ll = (y + LOG_L_FLOOR).log2();
                *c1 = (y + 0.01).log2();
                *c2 = 0.5 * ((p[2] + 0.01) / (p[0] + 0.01)).log2();
            });

        let sem = semantics.filter(|s| !s.is_empty());
        let sem_skin = sem.and_then(|s| s.resample_plane(SemanticKind::Skin, w, h, otn));
        let sem_subj = sem.and_then(|s| s.resample_subject(w, h, otn));
        let sem_sky_high = sem
            .filter(|s| s.plane(SemanticKind::Sky).is_some_and(|p| (p.tier & (TIER_SAM3 | TIER_EMBEDDED)) != 0))
            .and_then(|s| s.resample_plane(SemanticKind::Sky, w, h, otn));
        let radius = (w.max(h) as f32 / 300.0).max(3.0);

        let mut sky_seed = vec![0.0f32; len];
        let mut log_z_seed = vec![0.0f32; len];
        sky_seed
            .par_iter_mut()
            .zip(log_z_seed.par_iter_mut())
            .zip(depth_m.par_iter())
            .for_each(|((ss, lzs), &d)| {
                let is_sky = !d.is_finite() || d >= Z_CAP_M || d <= 0.0;
                *ss = if is_sky { 1.0 } else { 0.0 };
                let z = if is_sky { Z_CAP_M } else { d.clamp(Z_MIN_M, Z_CAP_M) };
                *lzs = z.log10();
            });
        drop(depth_m);
        let mut matte_inputs: Vec<&[f32]> = vec![&log_z_seed, &sky_seed];
        let subj_slot = sem_subj.as_deref().map(|raw| {
            let idx = matte_inputs.len();
            matte_inputs.push(raw);
            idx
        });
        let skin_slot = sem_skin.as_deref().map(|raw| {
            let idx = matte_inputs.len();
            matte_inputs.push(raw);
            idx
        });
        let refined = guided_matte(&matte_inputs, &g1, &g2, w, h, radius, 0.006);
        drop(sky_seed);
        drop(log_z_seed);
        drop(sem_subj);
        drop(sem_skin);
        let log_z_raw = &refined[0];
        let sky: Vec<f32> = refined[1].par_iter().map(|&s| ((s - 0.08) / 0.84).clamp(0.0, 1.0)).collect();
        let subj_soft = subj_slot.map(|idx| {
            let card_sigma = f64::from((short * 0.014).max(3.0));
            let lw = (w / 4).max(32).min(w);
            let lh = (h / 4).max(32).min(h);
            let small = gaussian_blur_nearest(&resize_box(&refined[idx], w, h, lw, lh), lw, lh, card_sigma * (lw as f64 / w as f64));
            let broad = resize_bilinear(&small, lw, lh, w, h);
            refined[idx]
                .par_iter()
                .zip(broad.par_iter())
                .map(|(&r, &b)| (0.55 * r + 0.45 * b).clamp(0.0, 1.0))
                .collect::<Vec<f32>>()
        });
        let skin_soft = skin_slot.map(|idx| refined[idx].iter().map(|&v| v.clamp(0.0, 1.0)).collect::<Vec<f32>>());

        let terrain_samples: Vec<f32> = log_z_raw
            .iter()
            .zip(&sky)
            .filter(|(_, s)| **s < 0.5)
            .step_by(7)
            .map(|(&lz, _)| lz)
            .collect();
        let (lz_near, lz_mid, lz_far, lz_top) = if terrain_samples.len() > 70 {
            (
                percentile_f32(&terrain_samples, 12.0),
                percentile_f32(&terrain_samples, 50.0),
                percentile_f32(&terrain_samples, 88.0),
                percentile_f32(&terrain_samples, 99.5),
            )
        } else {
            (0.5, 1.2, 2.2, 2.6)
        };
        let span = (lz_far - lz_near).max(0.35);
        let lz_sky = lz_top + SKY_GAP_DECADES;

        let mut log_z = vec![0.0f32; len];
        let mut log_z_plane = vec![0.0f32; len];
        log_z
            .par_iter_mut()
            .zip(log_z_plane.par_iter_mut())
            .zip(log_z_raw.par_iter().zip(sky.par_iter()))
            .for_each(|((lz, plane), (&raw, &s))| {
                let t = raw.min(lz_top);
                *lz = t;
                *plane = t + s * (lz_sky - t);
            });
        let lz_lo = log_z_plane.par_iter().copied().reduce(|| f32::INFINITY, f32::min);
        drop(refined);
        let nz = ((((lz_sky - lz_lo) / BIN_DECADES).ceil() as usize) + 1).clamp(6, 32);
        let inv_z_span = (nz - 1) as f32 / (lz_sky - lz_lo).max(1e-3);
        let zc: Vec<f32> = log_z_plane.par_iter().map(|&p| (p - lz_lo) * inv_z_span).collect();
        let u: Vec<f32> = log_z_plane.par_iter().map(|&p| ((p - lz_near) / span).clamp(0.0, 1.0)).collect();
        let (view_r, view_b) = srgb_red_blue(rgb);
        let fine_cell = ((short / 450.0).round() as usize).max(2);
        let coarse_cell = ((short / 85.0).round() as usize).max(6);
        let log_l_sq: Vec<f32> = log_l.par_iter().map(|&v| v * v).collect();
        let pixel_sigma = f64::from((short / 1300.0).max(0.6));
        let span_r = ((short * 0.014).round() as usize).max(2);
        let ((fine, coarse), (edge_calm, (log_l_soft, relief_wide))) = rayon::join(
            || {
                rayon::join(
                    || DepthGrid::new(&zc, w, h, nz, fine_cell, 1.4, None).mean_many([&log_l, &log_l_sq, &log_z, &view_r, &view_b]),
                    || DepthGrid::new(&zc, w, h, nz, coarse_cell, 1.6, None).mean_many([&log_l, &log_l_sq]),
                )
            },
            || {
                rayon::join(
                    || edge_calm_of(&log_z_plane, w, h),
                    || rayon::join(|| gaussian_blur_nearest(&log_l, w, h, pixel_sigma), || relief_of(&log_z_plane, w, h, span_r)),
                )
            },
        );
        drop(view_r);
        drop(view_b);
        drop(log_l_sq);
        drop(log_z_plane);
        let [mean_fine, mean_fine_sq, log_z_smooth, red_f, blue_f] = fine;
        let [mean_coarse, mean_coarse_sq] = coarse;
        let spread_fine: Vec<f32> = mean_fine_sq.par_iter().zip(mean_fine.par_iter()).map(|(&m2, &m)| (m2 - m * m).max(0.0).sqrt()).collect();
        let spread_coarse: Vec<f32> = mean_coarse_sq.par_iter().zip(mean_coarse.par_iter()).map(|(&m2, &m)| (m2 - m * m).max(0.0).sqrt()).collect();
        drop(mean_fine_sq);
        drop(mean_coarse_sq);
        let plane_luma: Vec<f32> = mean_coarse.par_iter().map(|&m| m.exp2() - LOG_L_FLOOR).collect();

        let mut pop_ev = vec![0.0f32; len];
        let mut shadow_guard = vec![0.0f32; len];
        pop_ev
            .par_iter_mut()
            .zip(shadow_guard.par_iter_mut())
            .enumerate()
            .for_each(|(i, (pop, sg_slot))| {
                let near_f = 1.0 - u[i];
                let solid = 1.0 - sky[i];
                let sg = luma[i] / (luma[i] + 0.006);
                *sg_slot = sg;
                let qf = 1.0 / (1.0 + (spread_fine[i] / 0.42).powi(2));
                let qc = 1.0 / (1.0 + (spread_coarse[i] / 0.60).powi(2));
                let tex = log_l_soft[i] - mean_fine[i];
                let form = mean_fine[i] - mean_coarse[i];
                let skin_px = skin_soft.as_ref().map_or(0.0, |m| m[i]);
                let gt = (TEXTURE_GAIN[0] + TEXTURE_GAIN[1] * near_f) * solid * edge_calm[i] * sg * qf * (1.0 - 0.55 * skin_px);
                let gf = (FORM_GAIN[0] + FORM_GAIN[1] * near_f) * (0.45 + 0.55 * solid) * qc;
                let val = gt * tex * (-(tex / 0.55).powi(2)).exp() + gf * form * (-(form / 0.70).powi(2)).exp();
                *pop = val.clamp(-0.22, 0.22);
            });
        drop(log_l_soft);
        drop(mean_fine);
        drop(spread_fine);
        drop(spread_coarse);

        let geo_weight: Vec<f32> = (0..len).into_par_iter().map(|i| (1.0 - sky[i]) * edge_calm[i] * (1.0 - smoothstep(u[i], 0.55, 0.98))).collect();
        drop(edge_calm);
        let planes = Planes {
            w,
            h,
            f_px,
            nz,
            coarse_cell,
            rgb,
            luma: &luma,
            log_l: &log_l,
            sky: &sky,
            u: &u,
            log_z: &log_z,
            zc: &zc,
            geo_weight: &geo_weight,
            mean_coarse: &mean_coarse,
            lz_mid,
            lz_far,
            span,
        };
        let (light, (open_sky, (crease, (clear_blue, sky_seen, clear_fraction)))) = rayon::join(
            || planes.light(&log_z_smooth, &shadow_guard),
            || {
                rayon::join(
                    || planes.open_sky(&plane_luma, sem_sky_high.as_deref(), &g1, &g2),
                    || rayon::join(|| contact_occlusion(&log_z_smooth, w, h, f_px), || clear_sky(&red_f, &blue_f, &sky)),
                )
            },
        );
        drop(shadow_guard);
        drop(log_z_smooth);
        drop(red_f);
        drop(blue_f);
        drop(sem_sky_high);
        drop(g1);
        drop(g2);
        drop(luma);
        drop(log_l);
        drop(zc);
        drop(mean_coarse);
        drop(downsampled);
        let Lighting { nx_s, ny_s, nz_s, facing, sky_facing, up_vec, facing_mean, up_mean, n_mean, b_light, fit_trust } = light;
        let OpenSky { air_rgb, p75, sky_gap, night_gate, supported_sky } = open_sky;
        let hard_light = if sky_seen > 0.02 { clear_fraction } else { 0.35 };
        let directional = LIGHT_SCALE * fit_trust * hard_light;

        let z_near_m = 10.0f32.powf(lz_near);
        let z_top_m = 10.0f32.powf(lz_top);
        let aerial_scale = smoothstep(lz_far, 1.15, 2.05);
        let z_atm = (0.55 * (z_top_m - z_near_m)).max(1.0);

        let whole_sky_clear = smoothstep(clear_fraction, 0.45, 0.80);
        let sky_burn_ev = -(0.26 + 0.20 * sky_gap).min(0.62);
        let subject_lift_ev = (0.08 + 0.11 * sky_gap).min(0.28);

        let cx_f = (w - 1) as f32 * 0.5;
        let cy_f = (h - 1) as f32 * 0.5;
        let mut scene_maps = vec![[0.0f32; 4]; len];
        let mut print_maps = vec![[0.0f32; 2]; len];
        let mut subject_weight = vec![1.0f32; len];

        scene_maps
            .par_chunks_mut(w)
            .zip(print_maps.par_chunks_mut(w))
            .zip(subject_weight.par_chunks_mut(w))
            .enumerate()
            .for_each(|(j, ((s_row, p_row), w_row))| {
                let y_ray = j as f32 - cy_f;
                let row_off = j * w;
                for i in 0..w {
                    let x_ray = i as f32 - cx_f;
                    let idx = row_off + i;
                    let near_f = 1.0 - u[idx];
                    let far_f = u[idx];
                    let solid = 1.0 - sky[idx];
                    let gw = geo_weight[idx];

                    let ambient_form = (0.07 * (facing[idx] - facing_mean) + 0.04 * (sky_facing[idx] - up_mean)).clamp(-0.09, 0.09);
                    let shade = b_light[0] * (nx_s[idx] - n_mean[0]) + b_light[1] * (ny_s[idx] - n_mean[1]) + b_light[2] * (nz_s[idx] - n_mean[2]);
                    let light_ev = directional * 0.10 * (LIGHT_GAIN * shade / 0.10).tanh();
                    let form_ev = gw * ((1.0 - 0.5 * directional.min(1.0)) * ambient_form + light_ev);

                    let open_shade = 1.0 / (1.0 + plane_luma[idx] / 0.18);
                    let skylight_cool = 0.014 * gw * sky_facing[idx].clamp(0.0, 1.0) * (0.35 + 0.65 * open_shade);
                    let bounce_warm = 0.010 * gw * (facing[idx] * (0.5 + 0.5 * near_f) + 0.6 * (-sky_facing[idx]).clamp(0.0, 1.0));
                    let sun_warm = 0.007 * directional * gw * (shade / 0.6).tanh();
                    let temp = bounce_warm - skylight_cool + sun_warm;

                    let cont = 1.0 - smoothstep(relief_wide[idx], 0.035, 0.11);
                    let within = 1.0 - smoothstep(log_z[idx], 1.30, 1.85);
                    let ao_ev = -0.12 * AO_SCALE * solid * cont * within * (1.0 - (-crease[idx] / 0.45).exp());

                    let subj_px = subj_soft.as_ref().map_or(0.0, |m| m[idx]);
                    let skin_px = skin_soft.as_ref().map_or(0.0, |m| m[idx]);
                    let z_m = 10.0f32.powf(log_z[idx]);
                    let airlight = (1.0 - (-((z_m - z_near_m).max(0.0)) / z_atm).exp()) * solid;
                    let aerial_air = aerial_scale * airlight * (1.0 - 0.85 * subj_px);
                    let recess = 0.012 * far_f.powf(1.35) * solid * (1.0 - 0.70 * subj_px);

                    let bright_gate = night_gate * ((plane_luma[idx] - 0.03 * p75) / (0.06 * p75).max(0.01)).clamp(0.0, 1.0);
                    let sky_f = supported_sky[idx] * bright_gate;
                    let airy = clear_blue[idx] + (1.0 - clear_blue[idx]) * 0.6 * whole_sky_clear;
                    let height = (x_ray * up_vec[0] + y_ray * up_vec[1]) / f_px + up_vec[2];
                    let top_grad = 0.25 + 0.75 * smoothstep(height, -0.537, 0.641);
                    let sky_map = sky_f * (sky_burn_ev * (0.45 + 0.55 * top_grad) * (1.0 - 0.78 * airy)) * (1.0 - 0.75 * subj_px);

                    let shadow_gate = ((0.15 - plane_luma[idx]) / 0.14).clamp(0.0, 1.0);
                    let mut fg_map = (subject_lift_ev + 0.24 * shadow_gate) * near_f * solid;
                    if subj_soft.is_some() {
                        let dodge_target = 0.18 * subj_px * shadow_gate * (1.0 - sky_f);
                        fg_map += subj_px * (dodge_target - fg_map).clamp(-0.12, 0.12);
                    }

                    let enlarger_ev = (fg_map + sky_map) + form_ev + ao_ev;
                    let mut grade_delta = 0.08 * near_f * solid - 0.03 * far_f - 0.05 * aerial_air;
                    grade_delta -= 0.40 * skin_px * grade_delta.max(0.0);

                    s_row[i] = [temp, aerial_air, recess, pop_ev[idx]];
                    p_row[i] = [enlarger_ev, grade_delta];
                    w_row[i] = (1.0 - 0.82 * far_f * far_f).clamp(0.15, 1.0);
                }
            });

        Some(DepthField { id: next_id(), w, h, air_rgb, scene_maps, print_maps, subject_weight })
    }

    pub fn sample_scene(&self, u: f32, v: f32) -> [f32; 4] {
        let fx = (u * (self.w - 1) as f32).clamp(0.0, (self.w - 1) as f32);
        let fy = (v * (self.h - 1) as f32).clamp(0.0, (self.h - 1) as f32);
        let ix = (fx.floor() as usize).min(self.w - 2);
        let iy = (fy.floor() as usize).min(self.h - 2);
        let tx = fx - ix as f32;
        let ty = fy - iy as f32;
        let one_tx = 1.0 - tx;
        let one_ty = 1.0 - ty;
        let p00 = self.scene_maps[iy * self.w + ix];
        let p10 = self.scene_maps[iy * self.w + ix + 1];
        let p01 = self.scene_maps[(iy + 1) * self.w + ix];
        let p11 = self.scene_maps[(iy + 1) * self.w + ix + 1];
        let mut out = [0.0f32; 4];
        for c in 0..4 {
            let lo = p00[c] * one_tx + p10[c] * tx;
            let hi = p01[c] * one_tx + p11[c] * tx;
            out[c] = lo * one_ty + hi * ty;
        }
        out
    }

    pub fn sample_print(&self, u: f32, v: f32) -> [f32; 2] {
        let fx = (u * (self.w - 1) as f32).clamp(0.0, (self.w - 1) as f32);
        let fy = (v * (self.h - 1) as f32).clamp(0.0, (self.h - 1) as f32);
        let ix = (fx.floor() as usize).min(self.w - 2);
        let iy = (fy.floor() as usize).min(self.h - 2);
        let tx = fx - ix as f32;
        let ty = fy - iy as f32;
        let one_tx = 1.0 - tx;
        let one_ty = 1.0 - ty;
        let p00 = self.print_maps[iy * self.w + ix];
        let p10 = self.print_maps[iy * self.w + ix + 1];
        let p01 = self.print_maps[(iy + 1) * self.w + ix];
        let p11 = self.print_maps[(iy + 1) * self.w + ix + 1];
        [
            (p00[0] * one_tx + p10[0] * tx) * one_ty + (p01[0] * one_tx + p11[0] * tx) * ty,
            (p00[1] * one_tx + p10[1] * tx) * one_ty + (p01[1] * one_tx + p11[1] * tx) * ty,
        ]
    }

    pub fn sample_weight(&self, u: f32, v: f32) -> f32 {
        let fx = (u * (self.w - 1) as f32).clamp(0.0, (self.w - 1) as f32);
        let fy = (v * (self.h - 1) as f32).clamp(0.0, (self.h - 1) as f32);
        let ix = (fx.floor() as usize).min(self.w - 2);
        let iy = (fy.floor() as usize).min(self.h - 2);
        let tx = fx - ix as f32;
        let ty = fy - iy as f32;
        let lo = self.subject_weight[iy * self.w + ix] * (1.0 - tx) + self.subject_weight[iy * self.w + ix + 1] * tx;
        let hi = self.subject_weight[(iy + 1) * self.w + ix] * (1.0 - tx) + self.subject_weight[(iy + 1) * self.w + ix + 1] * tx;
        lo * (1.0 - ty) + hi * ty
    }
}

pub(super) fn apply_depth_scene_cpu(pixels: &mut [[f32; 3]], region: Region, frame: Size, field: &DepthField, strength: f32) {
    let inv_w = 1.0 / (frame.w.saturating_sub(1).max(1) as f32);
    let inv_h = 1.0 / (frame.h.saturating_sub(1).max(1) as f32);
    let exp2 = exp2_table();
    let air = field.air_rgb;
    pixels.par_chunks_mut(region.w.max(1)).enumerate().for_each(|(j, row)| {
        let v = (region.y + j) as f32 * inv_h;
        for (i, dst) in row.iter_mut().enumerate() {
            let u = (region.x + i) as f32 * inv_w;
            let lin = dst.map(|v| v.max(0.0));
            let y = (LUMA_2020[0] * lin[0] + LUMA_2020[1] * lin[1]) + LUMA_2020[2] * lin[2];
            let m = field.sample_scene(u, v);
            let in_shadow = 1.0 / (1.0 + y * 4.0);
            let ext = (0.022 * m[1]) * (1.0 - in_shadow);
            let tone = strength * (m[0] + ext);
            let scatter = strength * ((0.17 * m[1]) * (0.30 + 0.70 * in_shadow) + m[2]);
            let wb = [1.0 + tone, 1.0 + 0.10 * tone, 1.0 - 1.05 * tone];
            let mut rgb = [lin[0] * wb[0], lin[1] * wb[1], lin[2] * wb[2]];
            for c in 0..3 {
                rgb[c] += scatter * (air[c] * y - rgb[c]);
            }
            let out_y = ((LUMA_2020[0] * rgb[0] + LUMA_2020[1] * rgb[1]) + LUMA_2020[2] * rgb[2]).max(1e-6);
            let scale = (y / out_y) * fast_exp2(strength * m[3], exp2);
            *dst = [(rgb[0] * scale).max(0.0), (rgb[1] * scale).max(0.0), (rgb[2] * scale).max(0.0)];
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_min_max(src: &[f32], w: usize, h: usize, radius: usize) -> (Vec<f32>, Vec<f32>) {
        let r = radius as isize;
        let mut hmin = vec![0.0f32; w * h];
        let mut hmax = vec![0.0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                let lo = (x as isize - r).max(0) as usize;
                let hi = (x as isize + r).min(w as isize - 1) as usize;
                let mut mn = f32::INFINITY;
                let mut mx = f32::NEG_INFINITY;
                for sx in lo..=hi {
                    let v = src[y * w + sx];
                    mn = mn.min(v);
                    mx = mx.max(v);
                }
                hmin[y * w + x] = mn;
                hmax[y * w + x] = mx;
            }
        }
        let mut omin = vec![0.0f32; w * h];
        let mut omax = vec![0.0f32; w * h];
        for y in 0..h {
            let lo = (y as isize - r).max(0) as usize;
            let hi = (y as isize + r).min(h as isize - 1) as usize;
            for x in 0..w {
                let mut mn = f32::INFINITY;
                let mut mx = f32::NEG_INFINITY;
                for sy in lo..=hi {
                    mn = mn.min(hmin[sy * w + x]);
                    mx = mx.max(hmax[sy * w + x]);
                }
                omin[y * w + x] = mn;
                omax[y * w + x] = mx;
            }
        }
        (omin, omax)
    }

    #[test]
    fn min_max_van_herk_matches_naive() {
        for (w, h) in [(17, 13), (130, 70)] {
            let src: Vec<f32> = (0..w * h).map(|i| ((i * 37 + 11) % 97) as f32 * 0.03 - 1.2).collect();
            for r in [0, 1, 2, 7, 25] {
                let (a_mn, a_mx) = min_max_filter(&src, w, h, r);
                let (b_mn, b_mx) = naive_min_max(&src, w, h, r);
                assert_eq!(a_mn, b_mn, "min mismatch for {w}x{h} r={r}");
                assert_eq!(a_mx, b_mx, "max mismatch for {w}x{h} r={r}");
            }
        }
    }

    #[test]
    fn depth_field_caps_working_resolution() {
        let (w, h) = (1200, 800);
        let rgb = vec![[0.2f32, 0.25, 0.18]; w * h];
        let scene = Scene::from_rgb(w, h, rgb);
        let depth = DepthMap::synthetic(384, 256);
        let otn = [1.0 / w as f64, 0.0, 0.0, 0.0, 1.0 / h as f64, 0.0];
        let df = DepthField::build(&scene, &depth, otn).unwrap();
        assert_eq!(df.w, DEPTH_FIELD_MAX_EDGE);
        assert_eq!(df.h, 512);
        assert!(df.scene_maps.iter().all(|m| m.iter().all(|v| v.is_finite())));
        assert!(df.print_maps.iter().all(|m| m.iter().all(|v| v.is_finite())));
    }
}
