use rayon::prelude::*;

use crate::halation_tables::{DOWN_SD, KERNEL_TRUNCATE, LEVEL_MAX, LEVEL_VAR, UP_SD};
use crate::pyramid::Level;
use crate::texture::{Region, Size};

use super::curves::fast_exp10;
use super::stocks::FilmSpec;

const LEVEL_SWITCH: f64 = 2.29;
const LEVEL_TRUNCATE: f64 = 4.0;

const STANDARD_RHO: [f64; 6] = [
    0.137_065_612_686_123_08,
    0.563_905_878_026_561_8,
    1.395_355_973_329_486_7,
    3.085_120_274_349_044_7,
    5.727_854_691_694_248,
    8.950_530_222_865_076,
];

const STANDARD_AMP: [f64; 6] = [
    0.222_799_830_278_046_76,
    0.450_051_552_032_083,
    0.384_850_529_559_405_9,
    0.105_176_116_742_730_54,
    0.030_866_946_228_306_86,
    0.004_274_452_506_850_303,
];

const RING_RHO: [f64; 6] = [
    0.115_758_054_654_920_74,
    1.012_788_175_214_432_3,
    1.316_624_627_778_762_5,
    1.711_612_016_112_391_6,
    5.358_701_841_384_867_5,
    9.142_423_008_924_553,
];

const RING_AMP: [f64; 6] = [
    0.151_446_795_761_489_78,
    4.555_696_553_333_902,
    -8.157_281_246_891_346,
    4.542_081_970_975_406,
    0.046_665_729_878_548_806,
    0.003_987_585_934_265_932,
];

fn level_of(sigma: f64) -> usize {
    let mut n = 0;
    while n < LEVEL_MAX && (sigma / f64::from(2u32 << n)).powi(2) >= LEVEL_SWITCH {
        n += 1;
    }
    n
}

fn gaussian_taps(sigma: f64, radius: isize) -> Vec<f32> {
    let raw: Vec<f64> = (-radius..=radius).map(|x| (-0.5 / (sigma * sigma) * (x * x) as f64).exp()).collect();
    let total: f64 = raw.iter().sum();
    raw.iter().map(|v| (v / total) as f32).collect()
}

fn sampled_sum(sigma: f64) -> f64 {
    let radius = (KERNEL_TRUNCATE * sigma).ceil() as isize;
    (-radius..=radius).map(|x| (-0.5 / (sigma * sigma) * (x * x) as f64).exp()).sum()
}

#[derive(Clone)]
pub struct PyrOctave {
    pub level: usize,
    pub kernel: Vec<f32>,
    pub down: Vec<f32>,
    pub up: Vec<f32>,
}

impl PyrOctave {
    pub fn of(sigma: f64, forced_level: Option<usize>) -> PyrOctave {
        let level = forced_level.unwrap_or_else(|| level_of(sigma));
        if level == 0 {
            if sigma <= 0.15 {
                return PyrOctave { level: 0, kernel: vec![1.0], down: Vec::new(), up: Vec::new() };
            }
            let r = (KERNEL_TRUNCATE * sigma).ceil().max(1.0) as isize;
            return PyrOctave { level: 0, kernel: gaussian_taps(sigma, r), down: Vec::new(), up: Vec::new() };
        }
        let s = f64::from(1u32 << level);
        let blur = ((sigma / s).powi(2) - LEVEL_VAR).max(1e-12).sqrt();
        let kernel = gaussian_taps(blur, (LEVEL_TRUNCATE * blur).ceil().max(1.0) as isize);
        let down = gaussian_taps(DOWN_SD * s, 4 << level);
        let up = (0..1u32 << level)
            .flat_map(|p| {
                let raw: [f64; 4] = std::array::from_fn(|k| (-(f64::from(p) / s - (k as f64 - 1.0)).powi(2) / (2.0 * UP_SD * UP_SD)).exp());
                let total: f64 = raw.iter().sum();
                raw.map(|v| (v / total) as f32)
            })
            .collect();
        PyrOctave { level, kernel, down, up }
    }

    pub fn scale(&self) -> usize {
        1 << self.level
    }

    pub fn is_identity(&self) -> bool {
        self.level == 0 && self.kernel.len() <= 1
    }

    pub fn reach(&self) -> usize {
        if self.is_identity() {
            return 0;
        }
        let r = self.kernel.len() / 2;
        if self.level == 0 { r + 2 } else { self.scale() * (r + 3) + self.down.len() / 2 + 2 }
    }

    fn blurred(&self, base: &Level<1>, frame: Size) -> Level<1> {
        if self.level == 0 {
            return base.blurred(&self.kernel);
        }
        let s = self.scale();
        base.reduced(&self.down, s).blurred(&self.kernel).expanded(&self.up, s, frame)
    }
}

pub struct DirPlan {
    pub core: PyrOctave,
    pub tail: PyrOctave,
    pub core_w: f32,
    pub tail_w: f32,
    pub edge: f32,
    pub reach: usize,
}

impl DirPlan {
    pub fn build(spec: &FilmSpec, px_per_um: f64) -> DirPlan {
        let core = PyrOctave::of(spec.interimage_core_um * px_per_um, None);
        let tail = PyrOctave::of(spec.interimage_tail_um * px_per_um, None);
        let tail_w = spec.interimage_tail_w as f32;
        let reach = core.reach().max(tail.reach());
        DirPlan { core, tail, core_w: 1.0 - tail_w, tail_w, edge: spec.edge as f32, reach }
    }

    pub(super) fn spread_cpu(&self, plane: Vec<[f32; 1]>, src_r: Region, dst_r: Region, frame: Size) -> Vec<f32> {
        let base = Level::from_region(src_r, frame, plane);
        let core = self.core.blurred(&base, frame);
        let tail = self.tail.blurred(&base, frame);
        let mut out = vec![0.0f32; dst_r.w * dst_r.h];
        out.par_chunks_mut(dst_r.w.max(1)).enumerate().for_each(|(j, row)| {
            let py = dst_r.y + j;
            for (i, slot) in row.iter_mut().enumerate() {
                let px = dst_r.x + i;
                *slot = self.core_w * core.at(px, py)[0] + self.tail_w * tail.at(px, py)[0];
            }
        });
        out
    }
}

pub struct HalationPlan {
    pub active: bool,
    pub octaves: Vec<PyrOctave>,
    pub weights: Vec<f32>,
    pub back: [f32; 3],
    pub inv_one_plus_back: [f32; 3],
    pub flood: [f32; 4],
    pub inv_flood: [f32; 4],
    pub reach: usize,
}

impl HalationPlan {
    pub fn build(spec: &FilmSpec, px_per_um: f64, scale: f32, mismatch: [f32; 4]) -> HalationPlan {
        let back = [spec.halation[0] * scale, spec.halation[1] * scale, spec.halation[2] * scale];
        let inv_one_plus_back = back.map(|b| 1.0 / (1.0 + b));
        let has_mismatch = mismatch.iter().any(|&v| v != 0.0);
        let flood = if has_mismatch { mismatch.map(fast_exp10) } else { [1.0; 4] };
        let inv_flood = flood.map(|f| 1.0 / f);
        if !back.iter().any(|&b| b > 1e-6) {
            return HalationPlan {
                active: false,
                octaves: Vec::new(),
                weights: Vec::new(),
                back,
                inv_one_plus_back,
                flood,
                inv_flood,
                reach: 0,
            };
        }
        let core_px = (spec.halation_core_um * px_per_um).max(0.3);
        let is_ring = spec.halation_ring_um > 0.0;
        let (rhos, amps): (&[f64; 6], &[f64; 6]) = if is_ring { (&RING_RHO, &RING_AMP) } else { (&STANDARD_RHO, &STANDARD_AMP) };
        let shared = if is_ring {
            Some((1..=3).map(|i| level_of(rhos[i] * core_px)).min().unwrap_or(0))
        } else {
            None
        };
        let mut octaves = Vec::with_capacity(6);
        let mut raw = [0.0f64; 6];
        let mut reach = 0usize;
        for i in 0..6 {
            let sigma = rhos[i] * core_px;
            let forced = if is_ring && (1..=3).contains(&i) { shared } else { None };
            let oct = PyrOctave::of(sigma, forced);
            let mass = if oct.level == 0 {
                let s = sampled_sum(sigma);
                s * s
            } else {
                2.0 * std::f64::consts::PI * sigma * sigma
            };
            raw[i] = amps[i] * mass;
            reach = reach.max(oct.reach());
            octaves.push(oct);
        }
        let total: f64 = raw.iter().sum();
        let weights: Vec<f32> = raw.iter().map(|&v| (v / total) as f32).collect();
        HalationPlan {
            active: true,
            octaves,
            weights,
            back,
            inv_one_plus_back,
            flood,
            inv_flood,
            reach,
        }
    }

    fn scattered_light(&self, planes: &[Vec<f32>], src_r: Region, frame: Size) -> Level<1> {
        let len = src_r.w * src_r.h;
        let mut source = vec![[0.0f32]; len];
        source.par_iter_mut().enumerate().for_each(|(idx, dst)| {
            dst[0] = if planes.len() == 1 {
                planes[0][idx] * self.inv_flood[0]
            } else {
                let r = planes[0][idx] * self.inv_flood[0];
                let g = planes[1][idx] * self.inv_flood[1];
                let b = planes[2][idx] * self.inv_flood[2];
                (0.76 * r + 0.21 * g) + 0.03 * b
            };
        });

        let base = Level::from_region(src_r, frame, source);
        let mut reduced_cache: Vec<(usize, Level<1>)> = Vec::new();
        let mut sum: Option<Level<1>> = None;
        for (oct, &w) in self.octaves.iter().zip(&self.weights) {
            let blurred = if oct.level == 0 {
                oct.blurred(&base, frame)
            } else {
                let s = oct.scale();
                let reduced = match reduced_cache.iter().find(|(lvl, _)| *lvl == oct.level) {
                    Some((_, lvl)) => lvl,
                    None => {
                        let r = base.reduced(&oct.down, s);
                        reduced_cache.push((oct.level, r));
                        &reduced_cache.last().unwrap().1
                    }
                };
                reduced.blurred(&oct.kernel).expanded(&oct.up, s, frame)
            };
            sum = Some(blurred.add_into([w], sum.as_ref()));
        }
        sum.unwrap()
    }

    pub fn apply_cpu(&self, planes: Vec<Vec<f32>>, src_r: Region, dst_r: Region, frame: Size) -> Vec<Vec<f32>> {
        let glow = self.active.then(|| self.scattered_light(&planes, src_r, frame));
        planes.into_iter().enumerate().map(|(c, plane)| {
            let mut out = if src_r == dst_r {
                plane
            } else {
                let mut crop = vec![0.0; dst_r.w * dst_r.h];
                crop.par_chunks_mut(dst_r.w.max(1)).enumerate().for_each(|(j, row)| {
                    let start = (dst_r.y + j - src_r.y) * src_r.w + dst_r.x - src_r.x;
                    row.copy_from_slice(&plane[start..][..dst_r.w]);
                });
                crop
            };
            let back = self.back.get(c).copied().unwrap_or(0.0);
            if let Some(glow) = glow.as_ref().filter(|_| back > 0.0) {
                let inv_norm = self.inv_one_plus_back[c];
                let flood = self.flood[c];
                let inv_flood = self.inv_flood[c];
                out.par_chunks_mut(dst_r.w.max(1)).enumerate().for_each(|(j, row)| {
                    for (i, value) in row.iter_mut().enumerate() {
                        let scattered = glow.at(dst_r.x + i, dst_r.y + j)[0];
                        *value = (((*value * inv_flood + back * scattered) * inv_norm) * flood).max(1e-7);
                    }
                });
            } else {
                out.par_iter_mut().for_each(|v| *v = v.max(1e-7));
            }
            out
        }).collect()
    }
}
