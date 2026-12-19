use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use rayon::prelude::*;

use crate::film::CubeLut;

use super::curves::{CurveTable, fast_exp10};
use super::stocks::{ConcretePaper, FilmSpec, ScannerId, ScannerSource, Stock};

pub const BANDS: usize = 81;
pub const LUT_SIZE: usize = 33;
pub const NEGATIVE_DENSITY_MAX: f64 = 3.3;
pub const PRINT_DENSITY_MAX: f64 = 2.9;
pub const SLIDE_DENSITY_MAX: f64 = 3.9;
pub const ENLARGER_KELVIN: f64 = 3200.0;
pub const MID_GREY: f64 = 0.18;

pub const SRGB_TO_XYZ: [[f64; 3]; 3] = [
    [0.4124564, 0.3575761, 0.1804375],
    [0.2126729, 0.7151522, 0.0721750],
    [0.0193339, 0.1191920, 0.9503041],
];

pub const WHITE_XYZ: [f64; 3] = [
    SRGB_TO_XYZ[0][0] + SRGB_TO_XYZ[0][1] + SRGB_TO_XYZ[0][2],
    SRGB_TO_XYZ[1][0] + SRGB_TO_XYZ[1][1] + SRGB_TO_XYZ[1][2],
    SRGB_TO_XYZ[2][0] + SRGB_TO_XYZ[2][1] + SRGB_TO_XYZ[2][2],
];

pub const WHITE_XY: [f64; 2] = [
    WHITE_XYZ[0] / (WHITE_XYZ[0] + WHITE_XYZ[1] + WHITE_XYZ[2]),
    WHITE_XYZ[1] / (WHITE_XYZ[0] + WHITE_XYZ[1] + WHITE_XYZ[2]),
];

pub fn rec2020_to_xyz() -> [[f64; 3]; 3] {
    let raw = [
        [0.6369580, 0.1446169, 0.1688810],
        [0.2627002, 0.6779981, 0.0593017],
        [0.0000000, 0.0280727, 1.0609851],
    ];
    let mut out = [[0.0; 3]; 3];
    for r in 0..3 {
        let s = WHITE_XYZ[r] / (raw[r][0] + raw[r][1] + raw[r][2]);
        for c in 0..3 {
            out[r][c] = raw[r][c] * s;
        }
    }
    out
}

pub fn inv3(m: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let d = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    let c = |a: usize, b: usize, e: usize, f: usize| m[a][b] * m[e][f] - m[a][f] * m[e][b];
    [
        [c(1, 1, 2, 2) / d, -c(0, 1, 2, 2) / d, c(0, 1, 1, 2) / d],
        [-c(1, 0, 2, 2) / d, c(0, 0, 2, 2) / d, -c(0, 0, 1, 2) / d],
        [c(1, 0, 2, 1) / d, -c(0, 0, 2, 1) / d, c(0, 0, 1, 1) / d],
    ]
}

pub fn solve3(a: [[f64; 3]; 3], b: [f64; 3]) -> [f64; 3] {
    mul3_vec(inv3(a), b)
}

pub fn mul3(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut o = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            o[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    o
}

pub fn mul3_vec(m: [[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

pub fn mul3_f32(m: [[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

fn wl(i: usize) -> f64 {
    380.0 + 5.0 * i as f64
}

fn expit(z: f64) -> f64 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}

fn lobe(x: f64, mu: f64, s_lo: f64, s_hi: f64) -> f64 {
    let s = if x < mu { s_lo } else { s_hi };
    let d = (x - mu) / s;
    (-0.5 * d * d).exp()
}

fn band(x: f64, lo: f64, hi: f64, s_lo: f64, s_hi: f64) -> f64 {
    expit((x - lo) / s_lo) * expit((hi - x) / s_hi)
}

pub fn planck(temp_k: f64) -> [f64; BANDS] {
    let mut spd = [0.0; BANDS];
    for (i, slot) in spd.iter_mut().enumerate() {
        let lam = wl(i) * 1e-9;
        *slot = 1.0 / (lam.powi(5) * (1.438776877e-2 / (lam * temp_k)).exp_m1());
    }
    let at_560 = spd[36];
    for slot in &mut spd {
        *slot /= at_560;
    }
    spd
}

pub fn cie_cmf() -> [[f64; 3]; BANDS] {
    let mut out = [[0.0; 3]; BANDS];
    for (i, row) in out.iter_mut().enumerate() {
        let w = wl(i);
        let x = 1.056 * lobe(w, 599.8, 37.9, 31.0) + 0.362 * lobe(w, 442.0, 16.0, 26.7) - 0.065 * lobe(w, 501.1, 20.4, 26.2);
        let y = 0.821 * lobe(w, 568.8, 46.9, 40.5) + 0.286 * lobe(w, 530.9, 16.3, 31.1);
        let z = 1.217 * lobe(w, 437.0, 11.8, 36.0) + 0.681 * lobe(w, 459.0, 26.0, 13.8);
        *row = [x, y, z];
    }
    out
}

pub struct Colorimetry {
    pub cmf: [[f64; 3]; BANDS],
    pub daylight: [f64; BANDS],
    pub w_xyz: [[f64; 3]; BANDS],
    pub xyz_to_srgb: [[f64; 3]; 3],
    pub rec2020_to_xyz: [[f64; 3]; 3],
    pub xyz_to_rec2020: [[f64; 3]; 3],
}

pub fn colorimetry() -> &'static Colorimetry {
    static DATA: LazyLock<Colorimetry> = LazyLock::new(|| {
        let cmf = cie_cmf();
        let p = planck(6504.0);
        let mut shape = [0.0; BANDS];
        for i in 0..BANDS {
            let w = wl(i);
            let uv_roll = 0.25 + 0.75 * expit((w - 395.0) / 14.0);
            let air = 1.0 - 0.14 * lobe(w, 760.0, 8.0, 8.0) - 0.06 * lobe(w, 688.0, 7.0, 7.0);
            shape[i] = p[i] * uv_roll * air;
        }
        let mut a = [[0.0; 3]; 3];
        for i in 0..BANDS {
            let t = (wl(i) - 580.0) / 200.0;
            let terms = [shape[i], shape[i] * t, shape[i] * t * t];
            for r in 0..3 {
                for c in 0..3 {
                    a[r][c] += cmf[i][r] * terms[c];
                }
            }
        }
        let coef = solve3(a, WHITE_XYZ);
        let mut daylight = [0.0; BANDS];
        let mut w_xyz = [[0.0; 3]; BANDS];
        for i in 0..BANDS {
            let t = (wl(i) - 580.0) / 200.0;
            daylight[i] = shape[i] * (coef[0] + coef[1] * t + coef[2] * t * t);
            w_xyz[i] = [cmf[i][0] * daylight[i], cmf[i][1] * daylight[i], cmf[i][2] * daylight[i]];
        }
        let r2x = rec2020_to_xyz();
        Colorimetry {
            cmf,
            daylight,
            w_xyz,
            xyz_to_srgb: inv3(SRGB_TO_XYZ),
            rec2020_to_xyz: r2x,
            xyz_to_rec2020: inv3(r2x),
        }
    });
    &DATA
}

pub fn illuminant(kelvin: Option<f64>) -> [f64; BANDS] {
    let col = colorimetry();
    let Some(k) = kelvin else {
        return col.daylight;
    };
    let mut spd = planck(k);
    let y: f64 = (0..BANDS).map(|i| col.cmf[i][1] * spd[i]).sum();
    for v in &mut spd {
        *v /= y;
    }
    spd
}

pub fn lab_of_xyz(xyz: [f64; 3]) -> [f64; 3] {
    let f = |v: f64| if v > 0.008856 { v.cbrt() } else { 7.787 * v + 16.0 / 116.0 };
    let fx = f(xyz[0] / WHITE_XYZ[0]);
    let fy = f(xyz[1] / WHITE_XYZ[1]);
    let fz = f(xyz[2] / WHITE_XYZ[2]);
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

pub fn film_sensitivity(spec: &FilmSpec) -> Vec<[f64; BANDS]> {
    spec.sensitivity
        .iter()
        .map(|layer| {
            let (lo, hi, s_lo, s_hi) = layer.band;
            let mut vals = [0.0; BANDS];
            let mut peak = 0.0f64;
            for (i, slot) in vals.iter_mut().enumerate() {
                let w = wl(i);
                let mut shape = 1.0;
                for &(gain, centre, width) in layer.lobes {
                    shape += gain * lobe(w, centre, width, width);
                }
                let v = band(w, lo, hi, s_lo, s_hi) * shape.max(0.0);
                *slot = v;
                peak = peak.max(v);
            }
            for (i, slot) in vals.iter_mut().enumerate() {
                let w = wl(i);
                let mut v = *slot / peak;
                for &(gain, centre, width) in layer.leaks {
                    v += gain * lobe(w, centre, width, width);
                }
                *slot = v;
            }
            vals
        })
        .collect()
}

pub fn negative_dyes(spec: &FilmSpec) -> ([[f64; 3]; BANDS], [f64; BANDS]) {
    let mut dyes = [[0.0; 3]; BANDS];
    let mut base = [0.0; BANDS];
    let ms = spec.mask_strength;
    let coupler_range = 2.6;
    for i in 0..BANDS {
        let w = wl(i);
        let cyan = lobe(w, 692.0 + spec.dye_shift, 50.0, 60.0);
        let magenta = lobe(w, 548.0, 30.0, 27.0);
        let yellow = lobe(w, 446.0, 34.0, 29.0);
        let cyan_in_green = 0.13 * lobe(w, 552.0, 34.0, 38.0);
        let cyan_in_blue = 0.07 * lobe(w, 432.0, 30.0, 36.0);
        let magenta_in_blue = 0.20 * lobe(w, 436.0, 32.0, 34.0);
        let magenta_in_red = 0.04 * lobe(w, 652.0, 32.0, 36.0);
        let yellow_in_green = 0.05 * lobe(w, 512.0, 22.0, 24.0);
        let cyan_net = cyan + (1.0 - ms) * (cyan_in_green + cyan_in_blue);
        let magenta_net = magenta + magenta_in_red + (1.0 - ms) * magenta_in_blue;
        let yellow_net = yellow + yellow_in_green;
        let unreacted_mask = coupler_range * ms * (cyan_in_green + cyan_in_blue + magenta_in_blue);
        dyes[i] = [cyan_net, magenta_net, yellow_net];
        base[i] = 0.07 + 0.03 * lobe(w, 400.0, 30.0, 60.0) + unreacted_mask;
    }
    (dyes, base)
}

pub fn reversal_dyes() -> ([[f64; 3]; BANDS], [f64; BANDS]) {
    let mut dyes = [[0.0; 3]; BANDS];
    let mut base = [0.0; BANDS];
    for i in 0..BANDS {
        let w = wl(i);
        let cyan = lobe(w, 658.0, 44.0, 62.0) + 0.09 * lobe(w, 548.0, 34.0, 36.0) + 0.05 * lobe(w, 430.0, 30.0, 34.0);
        let magenta = lobe(w, 546.0, 27.0, 25.0) + 0.13 * lobe(w, 434.0, 30.0, 32.0) + 0.03 * lobe(w, 650.0, 30.0, 34.0);
        let yellow = lobe(w, 444.0, 38.0, 26.0) + 0.03 * lobe(w, 510.0, 20.0, 22.0);
        dyes[i] = [cyan, magenta, yellow];
        base[i] = 0.035 + 0.02 * lobe(w, 400.0, 30.0, 50.0);
    }
    (dyes, base)
}

pub fn paper_base(paper: ConcretePaper) -> [f64; BANDS] {
    let spec = paper.spec();
    let col = colorimetry();
    let mut cream = [0.0; BANDS];
    let mut stain = [0.0; BANDS];
    for i in 0..BANDS {
        let w = wl(i);
        cream[i] = expit((462.0 - w) / 22.0);
        stain[i] = lobe(w, 540.0, 36.0, 40.0);
    }
    let eval = |a: [f64; 2]| -> [f64; 2] {
        let mut xyz = [0.0; 3];
        for i in 0..BANDS {
            let r = spec.base_reflectance * (1.0 - a[0] * cream[i] - a[1] * stain[i]);
            for (acc, &w) in xyz.iter_mut().zip(&col.w_xyz[i]) {
                *acc += r * w;
            }
        }
        let scale = WHITE_XYZ[1] / xyz[1];
        let lab = lab_of_xyz([xyz[0] * scale, xyz[1] * scale, xyz[2] * scale]);
        [lab[1] - spec.white_ab[0], lab[2] - spec.white_ab[1]]
    };
    let mut a = [0.03f64, 0.01f64];
    for _ in 0..40 {
        let f0 = eval(a);
        if f0[0].abs().max(f0[1].abs()) < 1e-12 {
            break;
        }
        let eps = 1e-7;
        let f1 = eval([a[0] + eps, a[1]]);
        let f2 = eval([a[0], a[1] + eps]);
        let j00 = (f1[0] - f0[0]) / eps;
        let j10 = (f1[1] - f0[1]) / eps;
        let j01 = (f2[0] - f0[0]) / eps;
        let j11 = (f2[1] - f0[1]) / eps;
        let det = j00 * j11 - j01 * j10;
        let da0 = (j11 * f0[0] - j01 * f0[1]) / det;
        let da1 = (-j10 * f0[0] + j00 * f0[1]) / det;
        a[0] -= da0;
        a[1] -= da1;
    }
    let mut out = [0.0; BANDS];
    for i in 0..BANDS {
        out[i] = spec.base_reflectance * (1.0 - a[0] * cream[i] - a[1] * stain[i]);
    }
    out
}

pub fn paper_tint(paper: ConcretePaper) -> [f32; 3] {
    let base = paper_base(paper);
    let col = colorimetry();
    let mut xyz = [0.0; 3];
    for (&b, w_row) in base.iter().zip(&col.w_xyz) {
        for (acc, &w) in xyz.iter_mut().zip(w_row) {
            *acc += b * w;
        }
    }
    let rel = [xyz[0] / WHITE_XYZ[0], xyz[1] / WHITE_XYZ[1], xyz[2] / WHITE_XYZ[2]];
    [(rel[0] / rel[1]) as f32, 1.0, (rel[2] / rel[1]) as f32]
}

pub fn paper_spectra(paper: ConcretePaper) -> ([[f64; 3]; BANDS], [[f64; 3]; BANDS], [f64; BANDS]) {
    let mut sens = [[0.0; 3]; BANDS];
    let mut dyes = [[0.0; 3]; BANDS];
    for i in 0..BANDS {
        let w = wl(i);
        match paper {
            ConcretePaper::Endura => {
                sens[i] = [lobe(w, 700.0, 17.0, 15.0), lobe(w, 550.0, 15.0, 14.0), lobe(w, 470.0, 17.0, 14.0)];
                let c = lobe(w, 652.0, 43.0, 74.0) + 0.11 * lobe(w, 552.0, 34.0, 38.0) + 0.06 * lobe(w, 430.0, 32.0, 36.0);
                let m = lobe(w, 546.0, 30.0, 27.0) + 0.15 * lobe(w, 436.0, 32.0, 34.0) + 0.04 * lobe(w, 645.0, 34.0, 38.0);
                let y = lobe(w, 446.0, 52.0, 30.0) + 0.04 * lobe(w, 516.0, 22.0, 24.0);
                dyes[i] = [c, m, y];
            }
            ConcretePaper::Premier => {
                sens[i] = [lobe(w, 700.0, 16.0, 14.0), lobe(w, 550.0, 14.0, 13.0), lobe(w, 470.0, 16.0, 13.0)];
                let c = lobe(w, 650.0, 42.0, 74.0) + 0.10 * lobe(w, 550.0, 34.0, 36.0) + 0.06 * lobe(w, 430.0, 32.0, 36.0);
                let m = lobe(w, 544.0, 28.0, 26.0) + 0.14 * lobe(w, 434.0, 32.0, 34.0) + 0.04 * lobe(w, 645.0, 34.0, 38.0);
                let y = lobe(w, 448.0, 52.0, 29.0) + 0.04 * lobe(w, 516.0, 22.0, 24.0);
                dyes[i] = [c, m, y];
            }
            ConcretePaper::Crystal | ConcretePaper::Fiber => {
                sens[i] = [lobe(w, 696.0, 16.0, 14.0), lobe(w, 548.0, 14.0, 13.0), lobe(w, 468.0, 16.0, 13.0)];
                let c = lobe(w, 656.0, 42.0, 72.0) + 0.09 * lobe(w, 546.0, 32.0, 36.0) + 0.05 * lobe(w, 428.0, 30.0, 34.0);
                let m = lobe(w, 548.0, 28.0, 25.0) + 0.13 * lobe(w, 434.0, 30.0, 32.0) + 0.04 * lobe(w, 648.0, 32.0, 36.0);
                let y = lobe(w, 442.0, 50.0, 28.0) + 0.03 * lobe(w, 512.0, 20.0, 22.0);
                dyes[i] = [c, m, y];
            }
        }
    }
    (sens, dyes, paper_base(paper))
}

pub fn scanner_bands(scanner: ScannerId) -> [[f64; 3]; BANDS] {
    let spec = scanner.spec();
    let mut out = [[0.0; 3]; BANDS];
    let mut sums = [0.0; 3];
    match spec.source {
        ScannerSource::Led(params) => {
            for (i, row) in out.iter_mut().enumerate() {
                let w = wl(i);
                for c in 0..3 {
                    let v = lobe(w, params[c].0, params[c].1, params[c].1);
                    row[c] = v;
                    sums[c] += v;
                }
            }
        }
        ScannerSource::Halogen { kelvin, bands } => {
            let lamp = planck(kelvin);
            for (i, row) in out.iter_mut().enumerate() {
                let w = wl(i);
                for c in 0..3 {
                    let v = band(w, bands[c].0, bands[c].1, bands[c].2, bands[c].2) * lamp[i];
                    row[c] = v;
                    sums[c] += v;
                }
            }
        }
    }
    for row in &mut out {
        for c in 0..3 {
            row[c] /= sums[c];
        }
    }
    out
}

pub fn neutral_dye_amounts(
    dyes: &[[f64; 3]; BANDS],
    base_density: &[f64; BANDS],
    weights: &[[f64; 3]; BANDS],
    density_max: f64,
    steps: usize,
) -> (Vec<f64>, Vec<[f64; 3]>) {
    let mut clear = [0.0; 3];
    for i in 0..BANDS {
        let t = 10.0f64.powf(-base_density[i]);
        for c in 0..3 {
            clear[c] += t * weights[i][c];
        }
    }
    let ns: Vec<f64> = (0..steps).map(|s| density_max * (s as f64 / (steps - 1) as f64)).collect();
    let mut amounts: Vec<[f64; 3]> = ns.iter().map(|&n| [n, n, n]).collect();
    for (s, &n) in ns.iter().enumerate() {
        let mut a = amounts[s];
        for _ in 0..60 {
            let mut response = [0.0; 3];
            let mut jac = [[0.0; 3]; 3];
            for i in 0..BANDS {
                let d = base_density[i] + a[0] * dyes[i][0] + a[1] * dyes[i][1] + a[2] * dyes[i][2];
                let t = 10.0f64.powf(-d);
                for k in 0..3 {
                    response[k] += t * weights[i][k];
                    for j in 0..3 {
                        jac[k][j] -= t * dyes[i][j] * weights[i][k];
                    }
                }
            }
            let mut miss = [0.0; 3];
            let mut max_miss = 0.0f64;
            for k in 0..3 {
                miss[k] = (response[k] / clear[k]).log10() + n;
                max_miss = max_miss.max(miss[k].abs());
                for cell in &mut jac[k] {
                    *cell /= response[k];
                }
            }
            if max_miss < 1e-13 {
                break;
            }
            let step = solve3(jac, [-miss[0], -miss[1], -miss[2]]);
            for j in 0..3 {
                a[j] += step[j].clamp(-0.4, 0.4);
            }
        }
        amounts[s] = a;
    }
    (ns, amounts)
}

pub fn interp1(x: f64, xs: &[f64], ys: &[f64]) -> f64 {
    if x <= xs[0] {
        return ys[0];
    }
    let last = xs.len() - 1;
    if x >= xs[last] {
        return ys[last];
    }
    let hi = xs.partition_point(|&v| v < x).clamp(1, last);
    let lo = hi - 1;
    let t = (x - xs[lo]) / (xs[hi] - xs[lo]);
    ys[lo] + (ys[hi] - ys[lo]) * t
}

fn interp_amount(x: f64, ns: &[f64], amounts: &[[f64; 3]], k: usize) -> f64 {
    if x <= ns[0] {
        return amounts[0][k];
    }
    let last = ns.len() - 1;
    if x >= ns[last] {
        return amounts[last][k];
    }
    let hi = ns.partition_point(|&v| v < x).clamp(1, last);
    let lo = hi - 1;
    let t = (x - ns[lo]) / (ns[hi] - ns[lo]);
    amounts[lo][k] + (amounts[hi][k] - amounts[lo][k]) * t
}

pub fn dye_density_lut(
    dyes: &[[f64; 3]; BANDS],
    base_density: &[f64; BANDS],
    neutral_weights: &[[f64; 3]; BANDS],
    density_max: f64,
    read_weights: &[[f64; 3]; BANDS],
) -> CubeLut {
    let (ns, amounts) = neutral_dye_amounts(dyes, base_density, neutral_weights, density_max, 121);
    let mut per_axis = [[0.0; 3]; LUT_SIZE];
    for (idx, slot) in per_axis.iter_mut().enumerate() {
        let d = density_max * (idx as f64 / (LUT_SIZE - 1) as f64);
        for (k, cell) in slot.iter_mut().enumerate() {
            *cell = interp_amount(d, &ns, &amounts, k);
        }
    }
    let mut clear = [0.0; 3];
    for i in 0..BANDS {
        let t = 10.0f64.powf(-base_density[i]);
        for c in 0..3 {
            clear[c] += t * read_weights[i][c];
        }
    }
    let axis_ref = &per_axis;
    let data: Vec<[f32; 3]> = axis_ref
        .par_iter()
        .flat_map_iter(|iy| {
            let ay = iy[2];
            axis_ref.iter().flat_map(move |im| {
                let am = im[1];
                axis_ref.iter().map(move |ic| {
                    let ac = ic[0];
                    let mut resp = [0.0; 3];
                    for i in 0..BANDS {
                        let d = base_density[i] + ac * dyes[i][0] + am * dyes[i][1] + ay * dyes[i][2];
                        let t = 10.0f64.powf(-d);
                        for c in 0..3 {
                            resp[c] += t * read_weights[i][c];
                        }
                    }
                    [
                        (resp[0].max(1e-30) / clear[0]).log10() as f32,
                        (resp[1].max(1e-30) / clear[1]).log10() as f32,
                        (resp[2].max(1e-30) / clear[2]).log10() as f32,
                    ]
                })
            })
        })
        .collect();
    CubeLut::unit(LUT_SIZE, data)
}

pub fn lookup_density_lut(lut: &CubeLut, density_max: f32, d: [f32; 3]) -> [f32; 3] {
    let inv = 1.0 / density_max;
    lut.apply([d[0] * inv, d[1] * inv, d[2] * inv])
}

pub fn grey_card_densities(paper: ConcretePaper) -> [f64; 3] {
    let spec = paper.spec();
    let mid = spec.tone.mid_density;
    if !spec.is_ra4 {
        return [mid; 3];
    }
    let col = colorimetry();
    let (_, dyes, base) = paper_spectra(paper);
    let mut base_d = [0.0; BANDS];
    let mut clear = [0.0; 3];
    for i in 0..BANDS {
        base_d[i] = -base[i].log10();
        for (acc, &w) in clear.iter_mut().zip(&col.w_xyz[i]) {
            *acc += base[i] * w;
        }
    }
    let (ns, amounts) = neutral_dye_amounts(&dyes, &base_d, &col.w_xyz, PRINT_DENSITY_MAX, 121);
    let tint = paper_tint(paper);
    let aim = spec.white * ((1.0 - spec.glare) * 10.0f64.powf(-mid) + spec.glare);
    let eval = |d: [f64; 3]| -> [f64; 3] {
        let stack = [interp_amount(d[0], &ns, &amounts, 0), interp_amount(d[1], &ns, &amounts, 1), interp_amount(d[2], &ns, &amounts, 2)];
        let mut resp = [0.0; 3];
        for i in 0..BANDS {
            let t = base[i] * 10.0f64.powf(-(dyes[i][0] * stack[0] + dyes[i][1] * stack[1] + dyes[i][2] * stack[2]));
            for (acc, &w) in resp.iter_mut().zip(&col.w_xyz[i]) {
                *acc += t * w;
            }
        }
        let mut out = [0.0; 3];
        for c in 0..3 {
            let rel = resp[c] / clear[c];
            let tc = f64::from(tint[c]);
            let on = spec.white * ((1.0 - spec.glare) * rel * tc + spec.glare * tc * tc);
            out[c] = on / aim - 1.0;
        }
        out
    };
    let mut d = [mid; 3];
    for _ in 0..40 {
        let f0 = eval(d);
        if f0[0].abs().max(f0[1].abs()).max(f0[2].abs()) < 1e-12 {
            break;
        }
        let eps = 1e-7;
        let mut jac = [[0.0; 3]; 3];
        for j in 0..3 {
            let mut dp = d;
            dp[j] += eps;
            let fj = eval(dp);
            for r in 0..3 {
                jac[r][j] = (fj[r] - f0[r]) / eps;
            }
        }
        let step = solve3(jac, [-f0[0], -f0[1], -f0[2]]);
        for j in 0..3 {
            d[j] += step[j].clamp(-0.2, 0.2);
        }
    }
    d
}

#[derive(Clone)]
pub struct ScannerCalibration {
    pub channel_axis: [[f64; 257]; 3],
    pub neutral: [f64; 257],
    pub even_tables: [CurveTable; 3],
    pub matrix: [[f32; 3]; 3],
}

impl ScannerCalibration {
    pub fn record(&self, log_light: [f32; 3]) -> [f32; 3] {
        let cal = [
            self.even_tables[0].sample(-log_light[0]),
            self.even_tables[1].sample(-log_light[1]),
            self.even_tables[2].sample(-log_light[2]),
        ];
        mul3_f32(self.matrix, cal)
    }
}

#[derive(Clone)]
pub struct SilverToneTable {
    pub density: Arc<[f64]>,
    pub xyz_log: Arc<[[f64; 3]]>,
    pub xyz_log_f32: Arc<[[f32; 3]]>,
}

impl SilverToneTable {
    pub fn build(paper: ConcretePaper) -> SilverToneTable {
        let warmth = paper.spec().image_warmth;
        let col = colorimetry();
        let steps = 291;
        let mut shape = [0.0; BANDS];
        for (i, slot) in shape.iter_mut().enumerate() {
            *slot = 1.0 + warmth * (550.0 - wl(i)) / 100.0;
        }
        let mut density = Vec::with_capacity(steps);
        let mut xyz_log = Vec::with_capacity(steps);
        let mut xyz_log_f32 = Vec::with_capacity(steps);
        for s in 0..steps {
            let d = PRINT_DENSITY_MAX * (s as f64 / (steps - 1) as f64);
            let mut xyz = [0.0; 3];
            for (&sh, w_row) in shape.iter().zip(&col.w_xyz) {
                let t = 10.0f64.powf(-(d * sh));
                for (acc, &w) in xyz.iter_mut().zip(w_row) {
                    *acc += t * w;
                }
            }
            let row = [(xyz[0] / WHITE_XYZ[0]).log10(), (xyz[1] / WHITE_XYZ[1]).log10(), (xyz[2] / WHITE_XYZ[2]).log10()];
            density.push(d);
            xyz_log.push(row);
            xyz_log_f32.push(row.map(|v| v as f32));
        }
        SilverToneTable { density: density.into(), xyz_log: xyz_log.into(), xyz_log_f32: xyz_log_f32.into() }
    }

    pub fn relative_xyz(&self, d: f32) -> [f32; 3] {
        let t = (d * 100.0f32).clamp(0.0, 290.0);
        let i = (t.floor() as usize).min(289);
        let frac = t - i as f32;
        let lo = self.xyz_log_f32[i];
        let hi = self.xyz_log_f32[i + 1];
        [
            fast_exp10(lo[0] + (hi[0] - lo[0]) * frac),
            fast_exp10(lo[1] + (hi[1] - lo[1]) * frac),
            fast_exp10(lo[2] + (hi[2] - lo[2]) * frac),
        ]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum LutKey {
    Enlarger(Stock, ConcretePaper),
    PrintView(ConcretePaper),
    SlideView,
    Scanner(Stock, Option<ConcretePaper>, ScannerId),
}

static LUT_CACHE: LazyLock<Mutex<HashMap<LutKey, Arc<CubeLut>>>> = LazyLock::new(Default::default);

fn cached_lut(key: LutKey, build: impl FnOnce() -> CubeLut) -> Arc<CubeLut> {
    if let Some(lut) = LUT_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned() {
        return lut;
    }
    let lut = Arc::new(build());
    let mut cache = LUT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.entry(key).or_insert_with(|| lut.clone()).clone()
}

fn enlarger_weights(paper: ConcretePaper) -> [[f64; 3]; BANDS] {
    let (sens, _, _) = paper_spectra(paper);
    let lamp = planck(ENLARGER_KELVIN);
    let mut out = [[0.0; 3]; BANDS];
    for i in 0..BANDS {
        for c in 0..3 {
            out[i][c] = sens[i][c] * lamp[i];
        }
    }
    out
}

pub fn enlarger_lut(stock: Stock, paper: ConcretePaper) -> Arc<CubeLut> {
    cached_lut(LutKey::Enlarger(stock, paper), || {
        let (dyes, base) = negative_dyes(stock.spec());
        let weights = enlarger_weights(paper);
        dye_density_lut(&dyes, &base, &weights, NEGATIVE_DENSITY_MAX, &weights)
    })
}

pub fn print_view_lut(paper: ConcretePaper) -> Arc<CubeLut> {
    cached_lut(LutKey::PrintView(paper), || {
        let col = colorimetry();
        let (_, dyes, base) = paper_spectra(paper);
        let mut base_d = [0.0; BANDS];
        for i in 0..BANDS {
            base_d[i] = -base[i].log10();
        }
        dye_density_lut(&dyes, &base_d, &col.w_xyz, PRINT_DENSITY_MAX, &col.w_xyz)
    })
}

pub fn slide_view_lut() -> Arc<CubeLut> {
    cached_lut(LutKey::SlideView, || {
        let col = colorimetry();
        let (dyes, base) = reversal_dyes();
        dye_density_lut(&dyes, &base, &col.w_xyz, SLIDE_DENSITY_MAX, &col.w_xyz)
    })
}

pub fn scanner_lut(stock: Stock, paper: Option<ConcretePaper>, scanner: ScannerId) -> Arc<CubeLut> {
    cached_lut(LutKey::Scanner(stock, paper, scanner), || {
        let col = colorimetry();
        let bands = scanner_bands(scanner);
        if stock == Stock::Ektachrome100 {
            let (dyes, base) = reversal_dyes();
            dye_density_lut(&dyes, &base, &col.w_xyz, SLIDE_DENSITY_MAX, &bands)
        } else {
            let (dyes, base) = negative_dyes(stock.spec());
            let target_paper = paper.unwrap_or(ConcretePaper::Endura);
            let printing = enlarger_weights(target_paper);
            dye_density_lut(&dyes, &base, &printing, NEGATIVE_DENSITY_MAX, &bands)
        }
    })
}

pub fn scanner_calibration(stock: Stock, paper: Option<ConcretePaper>, scanner: ScannerId) -> ScannerCalibration {
    let spec = scanner.spec();
    let lut = scanner_lut(stock, paper, scanner);
    let is_slide = stock == Stock::Ektachrome100;
    let d_max = if is_slide { SLIDE_DENSITY_MAX } else { NEGATIVE_DENSITY_MAX };
    let mut neutral = [0.0f64; 257];
    let mut channel_axis = [[0.0f64; 257]; 3];
    for (i, n_slot) in neutral.iter_mut().enumerate() {
        let n = d_max * 0.999 * (i as f64 / 256.0);
        *n_slot = n;
        let out = lookup_density_lut(&lut, d_max as f32, [n as f32; 3]);
        for c in 0..3 {
            channel_axis[c][i] = f64::from(-out[c]);
        }
    }
    let samples: [f64; 9] = std::array::from_fn(|i| 0.12 + (0.62 * d_max - 0.12) * (i as f64 / 8.0));
    let eng_lut = (!is_slide).then(|| enlarger_lut(stock, paper.unwrap_or(ConcretePaper::Endura)));
    let mut rtr = [[0.0f64; 3]; 3];
    let mut rtf = [[0.0f64; 3]; 3];
    for &c0 in &samples {
        for &c1 in &samples {
            for &c2 in &samples {
                let raw = lookup_density_lut(&lut, d_max as f32, [c0 as f32, c1 as f32, c2 as f32]);
                let read = [
                    interp1(f64::from(-raw[0]), &channel_axis[0], &neutral),
                    interp1(f64::from(-raw[1]), &channel_axis[1], &neutral),
                    interp1(f64::from(-raw[2]), &channel_axis[2], &neutral),
                ];
                let reference = match &eng_lut {
                    Some(e) => {
                        let r = lookup_density_lut(e, d_max as f32, [c0 as f32, c1 as f32, c2 as f32]);
                        [f64::from(-r[0]), f64::from(-r[1]), f64::from(-r[2])]
                    }
                    None => [c0, c1, c2],
                };
                for a in 0..3 {
                    for b in 0..3 {
                        rtr[a][b] += read[a] * read[b];
                        rtf[a][b] += read[a] * reference[b];
                    }
                }
            }
        }
    }
    let inv_rtr = inv3(rtr);
    let sol = mul3(inv_rtr, rtf);
    let mut to_ref = [[0.0f64; 3]; 3];
    for r in 0..3 {
        let row_sum = sol[0][r] + sol[1][r] + sol[2][r];
        for c in 0..3 {
            to_ref[r][c] = sol[c][r] / row_sum;
        }
    }
    let mut matched = [[0.0f64; 3]; 3];
    let mut corr = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            let eye = if r == c { 1.0 } else { 0.0 };
            matched[r][c] = (1.0 - spec.printing_match) * eye + spec.printing_match * to_ref[r][c];
            corr[r][c] = eye + spec.colour[r][c];
        }
    }
    let m = mul3(corr, matched);
    let matrix = m.map(|row| row.map(|v| v as f32));
    let even_tables = std::array::from_fn(|c| {
        let lo = channel_axis[c][0] as f32;
        let hi = (channel_axis[c][256] as f32).max(lo + 1e-4);
        CurveTable::build(lo, hi, 4096, |x| interp1(x, &channel_axis[c], &neutral))
    });
    ScannerCalibration { channel_axis, neutral, even_tables, matrix }
}
