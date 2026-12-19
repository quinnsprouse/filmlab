use rayon::prelude::*;

use crate::grain::reflect;
use crate::texture::{Region, Size};

/// The samples of one axis of a pyramid level held by a region: `[lo, hi)` of the level's `n` samples. A sample
/// counts only when every input it reads lies inside its parent's span or is clamped at the level's own border, so
/// a window computes exactly the samples the whole frame would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) lo: usize,
    pub(crate) hi: usize,
    pub(crate) n: usize,
}

impl Span {
    pub(crate) fn len(self) -> usize {
        self.hi.saturating_sub(self.lo)
    }

    /// the level samples m (at full-resolution x = s·m) whose taps s·m ± r this span holds
    pub(crate) fn down(self, s: usize, r: usize) -> Span {
        let n = self.n.div_ceil(s);
        let lo = if self.lo == 0 { 0 } else { (self.lo + r).div_ceil(s) };
        let hi = if self.hi == self.n { n } else if self.hi <= r { 0 } else { ((self.hi - 1 - r) / s + 1).min(n) };
        Span { lo, hi: hi.max(lo), n }
    }

    pub(crate) fn blur(self, r: usize) -> Span {
        let lo = if self.lo == 0 { 0 } else { self.lo + r };
        let hi = if self.hi == self.n { self.n } else { self.hi.saturating_sub(r) };
        Span { lo, hi: hi.max(lo), n: self.n }
    }

    /// the full-resolution samples x whose level samples x/s − 1 ..= x/s + 2 this span holds
    pub(crate) fn up(self, s: usize, n: usize) -> Span {
        let lo = if self.lo == 0 { 0 } else { (s * (self.lo + 1)).min(n) };
        let hi = if self.hi == self.n { n } else { (s * self.hi.saturating_sub(2)).min(n) };
        Span { lo, hi: hi.max(lo), n }
    }

    pub(crate) fn meet(self, other: Span) -> Span {
        let (lo, hi) = (self.lo.max(other.lo), self.hi.min(other.hi));
        Span { lo, hi: hi.max(lo), n: self.n }
    }
}

fn accumulate<const N: usize>(pixel: &mut [f32; N], source: [f32; N], weight: f32) {
    for (channel, value) in pixel.iter_mut().zip(source) {
        *channel = weight.mul_add(value, *channel);
    }
}

fn add_scaled<const N: usize>(dst: &mut [[f32; N]], source: &[[f32; N]], weight: f32) {
    for (d, &s) in dst.as_flattened_mut().iter_mut().zip(source.as_flattened()) {
        *d = weight.mul_add(s, *d);
    }
}

#[inline]
fn accumulate_row<const N: usize>(row: &mut [[f32; N]], source: &[[f32; N]], x: isize, origin: usize, width: usize, weight: f32) {
    let offset = x - origin as isize;
    let left = (-offset).clamp(0, row.len() as isize) as usize;
    let right = (source.len() as isize - offset).clamp(0, row.len() as isize) as usize;
    let edge = |i: usize, pixel: &mut [f32; N]| {
        let sx = reflect(x + i as isize, width);
        let index = sx.saturating_sub(origin).min(source.len() - 1);
        accumulate(pixel, source[index], weight);
    };
    for (i, pixel) in row[..left].iter_mut().enumerate() {
        edge(i, pixel);
    }
    if right > left {
        let start = (left as isize + offset) as usize;
        add_scaled(&mut row[left..right], &source[start..], weight);
    }
    for (i, pixel) in row[right..].iter_mut().enumerate() {
        edge(right + i, pixel);
    }
}

pub(crate) fn blur_into<const N: usize>(
    src: &[[f32; N]],
    src_r: Region,
    dst: &mut [[f32; N]],
    dst_r: Region,
    frame: Size,
    kernel: &[f32],
    mix: impl Fn(f32, f32) -> f32 + Sync,
) {
    let radius = kernel.len() / 2;
    let w = dst_r.w.max(1);
    let rows = dst_r.h.div_ceil(rayon::current_num_threads()).max(kernel.len());
    dst.par_chunks_mut(rows * w).enumerate().for_each(|(band, pixels)| {
        let y = dst_r.y + band * rows;
        let mut next = y.saturating_sub(radius);
        let mut horizontal = vec![[0.0; N]; kernel.len() * w];
        let mut vertical = vec![[0.0; N]; w];
        for (j, row) in pixels.chunks_exact_mut(w).enumerate() {
            let py = y + j;
            while next <= py + radius && next < frame.h {
                let sy = next.saturating_sub(src_r.y).min(src_r.h - 1);
                let source = &src[sy * src_r.w..][..src_r.w];
                let filtered = &mut horizontal[next % kernel.len() * w..][..w];
                filtered.fill([0.0; N]);
                for (tap, &weight) in kernel.iter().enumerate() {
                    let x = (dst_r.x + tap) as isize - radius as isize;
                    accumulate_row(filtered, source, x, src_r.x, frame.w, weight);
                }
                next += 1;
            }

            vertical.fill([0.0; N]);
            for (tap, &weight) in kernel.iter().enumerate() {
                let sy = reflect((py + tap) as isize - radius as isize, frame.h);
                add_scaled(&mut vertical, &horizontal[sy % kernel.len() * w..][..w], weight);
            }
            for (d, &v) in row.as_flattened_mut().iter_mut().zip(vertical.as_flattened()) {
                *d = mix(*d, v);
            }
        }
    });
}

pub(crate) fn blur_separable<const N: usize>(src: &[[f32; N]], src_r: Region, dst_r: Region, frame: Size, kernel: &[f32]) -> Vec<[f32; N]> {
    let mut out = vec![[0.0; N]; dst_r.w * dst_r.h];
    if kernel.len() == 1 {
        out.par_chunks_mut(dst_r.w.max(1)).enumerate().for_each(|(j, row)| {
            let start = (dst_r.y + j - src_r.y) * src_r.w + (dst_r.x - src_r.x);
            row.copy_from_slice(&src[start..start + dst_r.w]);
        });
    } else {
        blur_into(src, src_r, &mut out, dst_r, frame, kernel, |_, pixel| pixel);
    }
    out
}

#[derive(Clone)]
pub(crate) struct Level<const N: usize = 3> {
    x: Span,
    y: Span,
    data: Vec<[f32; N]>,
}

impl<const N: usize> Level<N> {
    pub(crate) fn from_region(r: Region, frame: Size, data: Vec<[f32; N]>) -> Self {
        Self {
            x: Span { lo: r.x, hi: r.x + r.w, n: frame.w },
            y: Span { lo: r.y, hi: r.y + r.h, n: frame.h },
            data,
        }
    }

    fn region(&self) -> Region {
        Region { x: self.x.lo, y: self.y.lo, w: self.x.len(), h: self.y.len() }
    }

    pub(crate) fn at(&self, x: usize, y: usize) -> [f32; N] {
        self.data[(y - self.y.lo) * self.x.len() + (x - self.x.lo)]
    }

    fn resample<'a>(&self, span: Span, vertical: bool, taps: impl Fn(usize) -> (isize, &'a [f32]) + Sync) -> Self {
        let (x, y) = if vertical { (self.x, span) } else { (span, self.y) };
        let mut data = vec![[0.0; N]; x.len() * y.len()];
        data.par_chunks_mut(x.len().max(1)).enumerate().for_each(|(j, row)| {
            if vertical {
                let (start, weights) = taps(y.lo + j);
                for (k, &weight) in weights.iter().enumerate() {
                    let sy = reflect(start + k as isize, self.y.n) - self.y.lo;
                    let source = &self.data[sy * x.len()..][..x.len()];
                    add_scaled(row, source, weight);
                }
            } else {
                let source = &self.data[j * self.x.len()..][..self.x.len()];
                for (i, dst) in row.iter_mut().enumerate() {
                    let (start, weights) = taps(x.lo + i);
                    let offset = start - self.x.lo as isize;
                    if offset >= 0 && offset as usize + weights.len() <= source.len() {
                        for (&value, &weight) in source[offset as usize..].iter().zip(weights) {
                            accumulate(dst, value, weight);
                        }
                    } else {
                        for (k, &weight) in weights.iter().enumerate() {
                            let sx = reflect(start + k as isize, self.x.n) - self.x.lo;
                            accumulate(dst, source[sx], weight);
                        }
                    }
                }
            }
        });
        Self { x, y, data }
    }

    pub(crate) fn reduced(&self, weights: &[f32], scale: usize) -> Self {
        let radius = weights.len() / 2;
        let taps = |m| ((scale * m) as isize - radius as isize, weights);
        self.resample(self.x.down(scale, radius), false, taps).resample(self.y.down(scale, radius), true, taps)
    }

    pub(crate) fn blurred(&self, kernel: &[f32]) -> Self {
        let radius = kernel.len() / 2;
        let x = self.x.blur(radius);
        let y = self.y.blur(radius);
        let out = Region { x: x.lo, y: y.lo, w: x.len(), h: y.len() };
        let frame = Size { w: x.n, h: y.n };
        Self { x, y, data: blur_separable(&self.data, self.region(), out, frame, kernel) }
    }

    pub(crate) fn expanded(&self, weights: &[f32], scale: usize, frame: Size) -> Self {
        let taps = |q: usize| ((q / scale) as isize - 1, &weights[4 * (q % scale)..][..4]);
        self.resample(self.x.up(scale, frame.w), false, taps).resample(self.y.up(scale, frame.h), true, taps)
    }

    pub(crate) fn add_into(mut self, weight: [f32; N], acc: Option<&Self>) -> Self {
        let mix = |value: [f32; N], base: [f32; N]| std::array::from_fn(|c| weight[c].mul_add(value[c], base[c]));
        let Some(acc) = acc else {
            self.data.par_iter_mut().for_each(|v| *v = mix(*v, [0.0; N]));
            return self;
        };
        if self.x == acc.x && self.y == acc.y {
            self.data.par_iter_mut().zip(&acc.data).for_each(|(v, &base)| *v = mix(*v, base));
            return self;
        }
        let x = self.x.meet(acc.x);
        let y = self.y.meet(acc.y);
        let mut data = vec![[0.0; N]; x.len() * y.len()];
        data.par_chunks_mut(x.len().max(1)).enumerate().for_each(|(j, row)| {
            for (i, v) in row.iter_mut().enumerate() {
                *v = mix(self.at(x.lo + i, y.lo + j), acc.at(x.lo + i, y.lo + j));
            }
        });
        Self { x, y, data }
    }
}
