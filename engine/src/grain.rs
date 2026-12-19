use std::sync::{Arc, Mutex, OnceLock};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::film::{exp2_table, fast_exp2, fast_log2, log2_table};
use crate::grain_tables::{DOMAIN, SPECTRUM, SPECTRUM_SIZES};
use crate::texture::{Region, Size, luma};

// why: measured from Resolve renders of FilmVision's grain (scratchpad flc/grain): noise strength per unit of
// grainAmount, the field's mean offset, its sub-Gaussian marginal, and the softness and defocus blur scales
pub(crate) const AMPLITUDE: f32 = 0.3405;
pub(crate) const OFFSET: f32 = 0.107;
pub(crate) const FLATTEN: f32 = 0.003_703_8;
pub(crate) const FLATTEN_NORM: f32 = 0.988_68;
const SOFT_PER_SHORT_EDGE: f32 = 0.00463;
const DEFOCUS_PER_SHORT_EDGE: f32 = 0.00297;
pub(crate) const DOMAIN_STEPS: f32 = 5000.0;
pub(crate) const DOMAIN_TOP: f32 = 1.25;
pub(crate) const MINUS_TWO_LN2: f32 = -1.386_294_4;
pub(crate) const COS_STEPS: usize = 4096;
const SPECTRUM_STEP: f64 = 5.0;
const ENERGY_LEFT: f64 = 1e-4;
const MAX_RADIUS: usize = 64;
const RANK: usize = 3;
const KERNELS_KEPT: usize = 8;
// why: fitted to the luma spectra of 35 mm Portra 400, Gold 200 and CineStill 800T scans with each scan's pixel
// aperture allowed for (.scratch/film-study/grain/fit.py): a dye cloud and a clump as (peak power, sigma in cycles per
// frame short edge) at size 1, a 36x24 mm frame. The layers' own grain is coarser, and stills amounts are the grain's
// strength sampled at 4000 px on the short edge
const CLOUDS: [(f64, f64); 2] = [(1.0, 1083.27), (0.4401, 123.99)];
const LAYER_STRETCH: f64 = 2.5;
const REFERENCE: f64 = 4000.0;
const ALIASES: i32 = 24;
const FADE_FROM: f32 = 0.42;
const FADE_RATE: f32 = 10.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Structure {
    #[default]
    Cine,
    Stills,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrainParams {
    pub amount: f32,
    pub size: f32,
    pub softness: f32,
    pub defocus: f32,
    pub structure: Structure,
    pub color: f32,
    pub highlights: f32,
    pub seed: u32,
}

impl GrainParams {
    pub(crate) fn scale(&self) -> f32 {
        AMPLITUDE * self.amount
    }

    pub(crate) fn grains(&self) -> bool {
        self.amount > 0.0
    }

    pub(crate) fn grains_in_finish(&self) -> bool {
        self.structure == Structure::Stills && self.grains()
    }

    pub(crate) fn textured_part(self) -> GrainParams {
        match self.structure {
            Structure::Cine => GrainParams { color: 0.0, highlights: 1.0, ..self },
            Structure::Stills => GrainParams { amount: 0.0, size: 0.0, softness: 0.0, color: 0.0, highlights: 1.0, ..self },
        }
    }
}

pub(crate) fn cos_table() -> &'static [f32] {
    static TABLE: OnceLock<Vec<f32>> = OnceLock::new();
    TABLE.get_or_init(|| (0..=COS_STEPS).map(|i| (std::f64::consts::TAU * i as f64 / COS_STEPS as f64).cos() as f32).collect())
}

pub(crate) fn forward(v: f32) -> f32 {
    let t = v.clamp(0.0, DOMAIN_TOP) * DOMAIN_STEPS;
    let i = (t as usize).min(DOMAIN.len() - 2);
    DOMAIN[i] + (DOMAIN[i + 1] - DOMAIN[i]) * (t - i as f32)
}

pub(crate) fn inverse(u: f32) -> f32 {
    let last = DOMAIN.len() - 1;
    if u <= DOMAIN[0] {
        return 0.0;
    }
    if u >= DOMAIN[last] {
        return DOMAIN_TOP;
    }
    let i = DOMAIN.partition_point(|&d| d <= u).clamp(1, last) - 1;
    let f = (u - DOMAIN[i]) / (DOMAIN[i + 1] - DOMAIN[i]);
    (i as f32 + f) / DOMAIN_STEPS
}

fn gaussian(sigma: f64, radius: usize) -> Vec<f32> {
    let raw: Vec<f64> = (-(radius as isize)..=radius as isize).map(|k| (-0.5 * (k * k) as f64 / (sigma * sigma)).exp()).collect();
    let total: f64 = raw.iter().sum();
    raw.iter().map(|w| (w / total) as f32).collect()
}

pub(crate) fn defocus_weights(frame: Size, p: &GrainParams) -> Vec<f32> {
    let sigma = f64::from(DEFOCUS_PER_SHORT_EDGE * frame.short_edge() as f32 * (1.0 - p.defocus).max(0.0));
    if sigma < 0.05 { Vec::new() } else { gaussian(sigma, (6.0 * sigma + 0.5) as usize) }
}

pub(crate) fn soft_weights(frame: Size, p: &GrainParams) -> Vec<f32> {
    let sigma = f64::from(SOFT_PER_SHORT_EDGE * frame.short_edge() as f32 * p.softness.max(0.0).powf(1.5));
    if sigma <= 0.12 { Vec::new() } else { gaussian(sigma, (4.5 * sigma).ceil() as usize + 1) }
}

pub(crate) fn defocus_radius(frame: Size, p: &GrainParams) -> usize {
    defocus_weights(frame, p).len() / 2
}

pub(crate) fn reflect(i: isize, n: usize) -> usize {
    let n = n as isize;
    let r = if i < 0 { -i - 1 } else if i >= n { 2 * n - i - 1 } else { i };
    r.clamp(0, n - 1) as usize
}

pub(crate) fn pcg(v: u32) -> u32 {
    let state = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let word = ((state >> ((state >> 28) + 4)) ^ state).wrapping_mul(277_803_737);
    (word >> 22) ^ word
}

fn fill_noise(noise: &mut [f32], width: usize, [ox, oy]: [i32; 2], seed: u32) {
    let (log2, exp2, cos) = (log2_table(), exp2_table(), cos_table());
    let seeds = [1, 2].map(|k| pcg(seed.wrapping_mul(2).wrapping_add(k)));
    noise.par_chunks_mut(width).enumerate().for_each(|(j, row)| {
        let offsets = seeds.map(|s| pcg((oy as u32).wrapping_add(j as u32).wrapping_add(s)));
        for (i, v) in row.iter_mut().enumerate() {
            let x = (ox as u32).wrapping_add(i as u32);
            let [u1, u2] = offsets.map(|offset| ((pcg(x.wrapping_add(offset)) >> 9) as f32 + 0.5) * (1.0 / 8_388_608.0));
            let radius = fast_exp2(fast_log2(MINUS_TWO_LN2 * fast_log2(u1, log2), log2) * 0.5, exp2);
            let t = u2 * COS_STEPS as f32;
            let k = (t as usize).min(COS_STEPS - 1);
            *v = radius * (cos[k] + (cos[k + 1] - cos[k]) * (t - k as f32));
        }
    });
}

pub(crate) fn flatten(z: f32) -> f32 {
    (z - FLATTEN * (z * z * z)) / FLATTEN_NORM
}

#[derive(Clone, Copy)]
pub(crate) struct Mix {
    scale: f32,
    offset: f32,
    highlights: f32,
    shared: f32,
    layer: f32,
}

impl Mix {
    fn new(p: &GrainParams, shared: &Field, layers: Option<&Field>) -> Mix {
        let (offset, highlights, shared, layer) = match p.structure {
            Structure::Cine => (OFFSET, 1.0, 1.0, 0.0),
            Structure::Stills => {
                let color = p.color.clamp(0.0, 1.0);
                let shared = shared.kernel.sampling;
                let layer = layers.map_or(0.0, |l| l.kernel.sampling);
                (0.0, p.highlights, shared * (1.0 - color * color).sqrt(), layer * color)
            }
        };
        Mix { scale: p.scale(), offset, highlights, shared, layer }
    }

    pub(crate) fn grained(&self, c: [f32; 3], z: [f32; 3]) -> [f32; 3] {
        let fade = 1.0 + (self.highlights - 1.0) * ((luma(c) - FADE_FROM) * FADE_RATE).clamp(0.0, 1.0);
        let a = self.scale * fade;
        [0, 1, 2].map(|k| inverse(forward(c[k]) * (1.0 + a * (z[k] - self.offset))).clamp(0.0, 1.0))
    }

    pub(crate) fn symmetric_display(&self, c: [f32; 3], z: [f32; 3], display: impl Fn([f32; 3]) -> [f32; 3]) -> [f32; 3] {
        let (plain, up, down) = (display(c), display(self.grained(c, z)), display(self.grained(c, z.map(|v| -v))));
        [0, 1, 2].map(|k| plain[k] + (up[k] - down[k]) * 0.5)
    }

    pub(crate) fn words(&self) -> [f32; 6] {
        [self.offset, self.highlights, self.shared, self.layer, FADE_FROM, FADE_RATE]
    }
}

pub struct Kernel {
    pub(crate) sampling: f32,
    pub(crate) radius: usize,
    pub(crate) a: [Vec<f32>; RANK],
    pub(crate) b: [Vec<f32>; RANK],
}

impl Kernel {
    pub(crate) fn words(&self) -> impl Iterator<Item = f32> + '_ {
        self.a.iter().zip(&self.b).flat_map(|(a, b)| a.iter().chain(b).copied())
    }
}

fn spectrum_row(size: f64) -> Vec<f64> {
    let sizes: Vec<f64> = SPECTRUM_SIZES.iter().map(|&s| f64::from(s)).collect();
    let size = size.clamp(sizes[0], sizes[sizes.len() - 1]);
    let i = (sizes.partition_point(|&s| s <= size).max(1) - 1).min(sizes.len() - 2);
    let t = (size - sizes[i]) / (sizes[i + 1] - sizes[i]);
    SPECTRUM[i].iter().zip(&SPECTRUM[i + 1]).map(|(&a, &b)| (1.0 - t) * f64::from(a) + t * f64::from(b)).collect()
}

fn spectrum_at(row: &[f64], nu: f64) -> f64 {
    let top = (row.len() - 1) as f64 * SPECTRUM_STEP;
    if nu > top {
        return 0.0;
    }
    let t = nu / SPECTRUM_STEP;
    let i = (t as usize).min(row.len() - 2);
    row[i] + (row[i + 1] - row[i]) * (t - i as f64)
}

fn eigen(mut a: Vec<f64>, n: usize) -> (Vec<f64>, Vec<f64>) {
    let mut v = vec![0.0; n * n];
    for i in 0..n {
        v[i * n + i] = 1.0;
    }
    for _ in 0..60 {
        let off: f64 = (0..n).flat_map(|i| (0..n).filter(move |&j| j != i).map(move |j| (i, j))).map(|(i, j)| a[i * n + j] * a[i * n + j]).sum();
        if off < 1e-30 {
            break;
        }
        for p in 0..n {
            for q in p + 1..n {
                let apq = a[p * n + q];
                if apq.abs() < 1e-300 {
                    continue;
                }
                let theta = (a[q * n + q] - a[p * n + p]) / (2.0 * apq);
                let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
                let t = if theta == 0.0 { 1.0 } else { t };
                let c = 1.0 / (t * t + 1.0).sqrt();
                let s = t * c;
                for k in 0..n {
                    let (akp, akq) = (a[k * n + p], a[k * n + q]);
                    a[k * n + p] = c * akp - s * akq;
                    a[k * n + q] = s * akp + c * akq;
                }
                for k in 0..n {
                    let (apk, aqk) = (a[p * n + k], a[q * n + k]);
                    a[p * n + k] = c * apk - s * aqk;
                    a[q * n + k] = s * apk + c * aqk;
                }
                for k in 0..n {
                    let (vkp, vkq) = (v[k * n + p], v[k * n + q]);
                    v[k * n + p] = c * vkp - s * vkq;
                    v[k * n + q] = s * vkp + c * vkq;
                }
            }
        }
    }
    ((0..n).map(|i| a[i * n + i]).collect(), v)
}

fn grid(length: f64) -> usize {
    if length >= 1400.0 { 512 } else { 256 }
}

// why: the cine grain's spectrum is FilmVision's, folded for point sampling at this short edge (singular values of its
// kernel 1 : 0.12 : 0.01)
fn cine_spectrum(h: f64, size: f32) -> Vec<f64> {
    let n = grid(h);
    let half = n / 2;
    let row = spectrum_row(f64::from(size));
    let top = (row.len() - 1) as f64 * SPECTRUM_STEP;
    let fold = ((top / h + 0.5) as isize).min(6);
    (0..=half)
        .into_par_iter()
        .flat_map_iter(|b| (0..=half).map(move |a| (a, b)))
        .map(|(a, b)| {
            let (fx, fy) = (a as f64 / n as f64, b as f64 / n as f64);
            let mut s = 0.0;
            for m in -fold..=fold {
                for k in -fold..=fold {
                    s += spectrum_at(&row, h * (fx + m as f64).hypot(fy + k as f64));
                }
            }
            s
        })
        .collect()
}

fn sinc2(f: f64) -> f64 {
    if f == 0.0 {
        return 1.0;
    }
    let x = std::f64::consts::PI * f;
    (x.sin() / x).powi(2)
}

fn cloud_axes(n: usize, length: f64, size: f32, stretch: f64) -> Vec<(f64, Vec<f64>)> {
    CLOUDS
        .iter()
        .map(|&(power, sigma)| {
            let width = sigma / (f64::from(size) * stretch);
            let axis = (0..=n / 2)
                .map(|u| {
                    (-ALIASES..=ALIASES)
                        .map(|m| {
                            let f = u as f64 / n as f64 + f64::from(m);
                            (-0.5 * (f * length / width).powi(2)).exp() * sinc2(f)
                        })
                        .sum()
                })
                .collect();
            (power, axis)
        })
        .collect()
}

fn stills_spectrum(length: f64, size: f32, stretch: f64) -> Vec<f64> {
    let n = grid(length);
    let axes = cloud_axes(n, length, size, stretch);
    (0..=n / 2)
        .flat_map(|b| (0..=n / 2).map(move |a| (a, b)))
        .map(|(a, b)| axes.iter().map(|(power, axis)| power * axis[a] * axis[b]).sum())
        .collect()
}

fn variance(length: f64, size: f32, stretch: f64) -> f64 {
    let n = 256;
    let mean = |axis: &[f64]| (axis[0] + axis[n / 2] + 2.0 * axis[1..n / 2].iter().sum::<f64>()) / n as f64;
    length * length * cloud_axes(n, length, size, stretch).iter().map(|(power, axis)| power * mean(axis).powi(2)).sum::<f64>()
}

fn sampled(length: f64, size: f32, stretch: f64) -> f32 {
    (variance(length, size, stretch) / variance(REFERENCE, size, stretch)).sqrt() as f32
}

fn spatial_kernel(n: usize, mut quarter: Vec<f64>) -> (usize, Vec<f64>) {
    let half = n / 2;
    let fold_index = |u: usize| u.min(n - u);
    let at = |u: usize, v: usize| quarter[fold_index(v) * (half + 1) + fold_index(u)];
    let mean = (0..n).flat_map(|v| (0..n).map(move |u| (u, v))).map(|(u, v)| at(u, v)).sum::<f64>() / (n * n) as f64;
    let cosn: Vec<f64> = (0..n).map(|k| (std::f64::consts::TAU * k as f64 / n as f64).cos()).collect();
    for power in &mut quarter {
        *power = (*power / mean).sqrt();
    }
    let mut columns = Vec::new();
    let mut energy = 0.0;
    for x in 0..=MAX_RADIUS {
        let basis: Vec<_> = (0..n).map(|u| cosn[u * x % n]).collect();
        let column: Vec<f64> = quarter.chunks_exact(half + 1).map(|row| {
            let full = row.iter().chain(row[1..half].iter().rev());
            full.zip(&basis).map(|(a, b)| a * b).sum()
        }).collect();
        let power = (0..n).map(|v| column[fold_index(v)].powi(2)).sum::<f64>() / (n * n * n) as f64;
        columns.push(column);
        if x >= 2 && energy >= 1.0 - ENERGY_LEFT {
            break;
        }
        energy += if x == 0 { power } else { 2.0 * power };
    }
    let radius = columns.len() - 1;
    let n2 = (n * n) as f64;
    let side = 2 * radius + 1;
    let hv = |y: usize, x: usize| (0..n).map(|v| columns[x][fold_index(v)] * cosn[(v * y) % n]).sum::<f64>() / n2;
    let corner: Vec<f64> = (0..=radius).flat_map(|y| (0..=radius).map(move |x| (y, x))).map(|(y, x)| hv(y, x)).collect();
    let ker: Vec<f64> = (0..side * side)
        .map(|i| {
            let (y, x) = ((i / side).abs_diff(radius), (i % side).abs_diff(radius));
            corner[y * (radius + 1) + x]
        })
        .collect();
    (radius, ker)
}

fn build(n: usize, spectrum: Vec<f64>, sampling: f32) -> Kernel {
    let (radius, kernel) = spatial_kernel(n, spectrum);
    let side = 2 * radius + 1;
    let (values, vectors) = eigen(kernel, side);
    let mut order: Vec<usize> = (0..side).collect();
    order.sort_by(|&p, &q| values[q].abs().total_cmp(&values[p].abs()));
    let pairs: Vec<(Vec<f64>, Vec<f64>)> = order[..RANK]
        .iter()
        .map(|&k| {
            let s = values[k].abs().sqrt();
            let a: Vec<f64> = (0..side).map(|i| vectors[i * side + k] * s).collect();
            let b: Vec<f64> = a.iter().map(|x| x * values[k].signum()).collect();
            (a, b)
        })
        .collect();
    let norm = (0..side * side)
        .map(|i| pairs.iter().map(|(a, b)| a[i / side] * b[i % side]).sum::<f64>().powi(2))
        .sum::<f64>()
        .sqrt()
        .sqrt();
    let scaled = |v: &[f64]| v.iter().map(|x| (x / norm) as f32).collect::<Vec<f32>>();
    Kernel { sampling, radius, a: [0, 1, 2].map(|k| scaled(&pairs[k].0)), b: [0, 1, 2].map(|k| scaled(&pairs[k].1)) }
}

#[derive(PartialEq)]
struct KernelKey {
    structure: Structure,
    length: f64,
    size: f32,
    layer: bool,
}

fn kernel(structure: Structure, length: f64, size: f32, layer: bool) -> Arc<Kernel> {
    static CACHE: Mutex<Vec<(KernelKey, Arc<Kernel>)>> = Mutex::new(Vec::new());
    let key = KernelKey { structure, length, size, layer };
    if let Some((_, found)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == key) {
        return found.clone();
    }
    let stretch = if layer { LAYER_STRETCH } else { 1.0 };
    let (spectrum, sampling) = match structure {
        Structure::Cine => (cine_spectrum(length, size), 1.0),
        Structure::Stills => (stills_spectrum(length, size, stretch), sampled(length, size, stretch)),
    };
    let built = Arc::new(build(grid(length), spectrum, sampling));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() == KERNELS_KEPT {
        cache.remove(0);
    }
    cache.push((key, built.clone()));
    built
}

pub(crate) fn stills_field(pixels_per_24mm: f64, size: f32, layer: bool) -> Field {
    let kernel = kernel(Structure::Stills, pixels_per_24mm, size, layer);
    Field { margin: kernel.radius, soft: Vec::new(), kernel }
}

pub(crate) struct Grain {
    pub(crate) shared: Field,
    pub(crate) layers: Option<Field>,
    pub(crate) mix: Mix,
}

impl Grain {
    pub(crate) fn new(frame: Size, p: &GrainParams) -> Grain {
        let field = |layer: bool| {
            let kernel = kernel(p.structure, frame.short_edge() as f64, p.size, layer);
            let soft = soft_weights(frame, p);
            Field { margin: kernel.radius + soft.len() / 2, soft, kernel }
        };
        let shared = field(false);
        let layers = (p.structure == Structure::Stills && p.color > 0.0).then(|| field(true));
        let mix = Mix::new(p, &shared, layers.as_ref());
        Grain { shared, layers, mix }
    }

    pub(crate) fn layer_seeds(seed: u32) -> [u32; 3] {
        [1, 2, 3].map(|k| seed.wrapping_add(k))
    }

    pub(crate) fn apply(
        &self,
        frame: Size,
        out: Region,
        seed: u32,
        pixels: &mut [[f32; 3]],
        update: impl Fn(usize, &mut [f32; 3], [f32; 3]) + Sync,
    ) {
        let layers = self.layers.as_ref().map(|field| (field, self.mix.layer));
        apply_fields((&self.shared, self.mix.shared), layers, frame, out, seed, pixels, update);
    }
}

pub(crate) fn apply_fields(
    (shared, shared_weight): (&Field, f32),
    layers: Option<(&Field, f32)>,
    frame: Size,
    out: Region,
    seed: u32,
    pixels: &mut [[f32; 3]],
    update: impl Fn(usize, &mut [f32; 3], [f32; 3]) + Sync,
) {
    const BAND_ROWS: usize = 256;
    let width = out.w.max(1);
    for (band, slice) in pixels.chunks_mut(BAND_ROWS * width).enumerate() {
        let start = band * BAND_ROWS;
        let region = Region { y: out.y + start, h: slice.len() / width, ..out };
        let common = shared.render(frame, region, seed);
        let color = layers.map(|(field, weight)| (Grain::layer_seeds(seed).map(|s| field.render(frame, region, s)), weight));
        slice.par_iter_mut().enumerate().for_each(|(i, pixel)| {
            let z = shared_weight * common[i];
            let noise = color.as_ref().map_or([z; 3], |(rgb, weight)| std::array::from_fn(|c| z + weight * rgb[c][i]));
            update(start * width + i, pixel, noise);
        });
    }
}

pub(crate) struct Field {
    pub(crate) margin: usize,
    pub(crate) soft: Vec<f32>,
    pub(crate) kernel: Arc<Kernel>,
}

fn filter_row(dst: &mut [f32], source: &[f32], stride: usize, kernel: &[f32]) {
    dst.fill(0.0);
    for (tap, &weight) in kernel.iter().enumerate() {
        for (value, &sample) in dst.iter_mut().zip(&source[tap * stride..]) {
            *value += weight * sample;
        }
    }
}

impl Field {
    pub(crate) fn origin(&self, frame: Size, out: Region) -> [i32; 2] {
        let m = self.margin as i32;
        [out.x as i32 - m - (frame.w / 2) as i32, out.y as i32 - m - (frame.h / 2) as i32]
    }

    fn render(&self, frame: Size, out: Region, seed: u32) -> Vec<f32> {
        let (m, rs) = (self.margin, self.soft.len() / 2);
        let (nw, nh) = (out.w + 2 * m, out.h + 2 * m);
        let mut noise = vec![0.0f32; nw * nh];
        fill_noise(&mut noise, nw, self.origin(frame, out), seed);
        let zw = out.w + 2 * rs;
        let vh = out.h + 2 * rs;
        let mut field = vec![0.0; zw * vh];
        field.par_chunks_mut(zw).with_min_len(16).enumerate().for_each_init(
            || (vec![0.0; nw], vec![0.0; zw]),
            |(vertical, horizontal), (j, row)| {
                let source = &noise[j * nw..];
                for (a, b) in self.kernel.a.iter().zip(&self.kernel.b) {
                    filter_row(vertical, source, nw, b);
                    filter_row(horizontal, vertical, 1, a);
                    for (value, &layer) in row.iter_mut().zip(horizontal.iter()) {
                        *value += layer;
                    }
                }
                for value in row {
                    *value = flatten(*value);
                }
            },
        );
        if self.soft.is_empty() {
            return field;
        }
        let mut softened = vec![0.0; out.w * out.h];
        softened.par_chunks_mut(out.w).with_min_len(16).enumerate().for_each_init(
            || vec![0.0; zw],
            |vertical, (j, row)| {
                filter_row(vertical, &field[j * zw..], zw, &self.soft);
                filter_row(row, vertical, 1, &self.soft);
            },
        );
        softened
    }
}
