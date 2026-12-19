use std::sync::{Arc, LazyLock};

use crate::film::{exp2_table, fast_exp2, fast_log2, log2_table};

use super::stocks::{FilmKind, FilmSpec, ToneCurveSpec};

pub const CURVE_STEPS: usize = 8192;
pub const NEG_DOMAIN_MIN: f32 = -6.5;
pub const NEG_DOMAIN_MAX: f32 = 3.5;
pub const TONE_DOMAIN_MIN: f32 = -4.0;
pub const TONE_DOMAIN_MAX: f32 = 4.0;

pub fn fast_log10(x: f32) -> f32 {
    fast_log2(x, log2_table()) * std::f32::consts::LOG10_2
}

pub fn fast_exp10(x: f32) -> f32 {
    fast_exp2(x * std::f32::consts::LOG2_10, exp2_table())
}

pub fn fast_pow(x: f32, p: f32) -> f32 {
    fast_exp2(fast_log2(x, log2_table()) * p, exp2_table())
}

pub fn fast_sqrt(x: f32) -> f32 {
    if x <= 0.0 {
        0.0
    } else {
        fast_exp2(fast_log2(x, log2_table()) * 0.5, exp2_table())
    }
}

pub fn tanh_table() -> &'static CurveTable {
    static TABLE: LazyLock<CurveTable> = LazyLock::new(|| CurveTable::build(0.0, 8.0, 2048, f64::tanh));
    &TABLE
}

pub fn hypot_table() -> &'static CurveTable {
    static TABLE: LazyLock<CurveTable> = LazyLock::new(|| CurveTable::build(0.0, 4.0, 2048, |a| (a * a + 1e-4).sqrt() - 1e-2));
    &TABLE
}

pub fn softplus(z: f64) -> f64 {
    if z > 0.0 {
        z + (-z).exp().ln_1p()
    } else {
        z.exp().ln_1p()
    }
}

pub fn knee(x: f64, gamma: f64, x_lo: f64, w_lo: f64, x_hi: f64, w_hi: f64) -> f64 {
    gamma * (w_lo * softplus((x - x_lo) / w_lo) - w_hi * softplus((x - x_hi) / w_hi))
}

#[derive(Clone, Copy, Debug)]
pub struct CurveParams {
    pub gamma: [f64; 3],
    pub x_lo: [f64; 3],
    pub w_lo: [f64; 3],
    pub x_hi: [f64; 3],
    pub w_hi: [f64; 3],
    pub d_range: [f64; 3],
    pub fog: f64,
}

impl CurveParams {
    pub fn for_film(spec: &FilmSpec, push: f64) -> CurveParams {
        let mut gamma = [0.0; 3];
        let mut d_range = [0.0; 3];
        let mut x_lo = [0.0; 3];
        let mut w_lo = [0.0; 3];
        let mut x_hi = [0.0; 3];
        let mut w_hi = [0.0; 3];
        let clear = if spec.kind == FilmKind::Reversal { reversal_clear_points(spec) } else { [0.0; 3] };
        let pos_push = push.max(0.0);
        for k in 0..3 {
            gamma[k] = spec.gamma[k] * (1.0 + spec.push_gamma[k] * push);
            if spec.kind == FilmKind::Reversal {
                d_range[k] = spec.d_range[k] * (1.0 - 0.05 * pos_push);
                w_lo[k] = spec.toe_w[k];
                w_hi[k] = spec.shoulder_w[k];
                x_hi[k] = clear[k] - spec.push_speed * push;
                x_lo[k] = x_hi[k] - d_range[k] / gamma[k];
            } else {
                d_range[k] = spec.d_range[k] * (1.0 + 0.03 * push);
                x_lo[k] = spec.toe_x[k] - spec.push_speed * push;
                x_hi[k] = x_lo[k] + d_range[k] / gamma[k];
                w_lo[k] = spec.toe_w[k] * (1.0 + 0.12 * pos_push);
                w_hi[k] = spec.shoulder_w[k];
            }
        }
        let fog = if spec.kind == FilmKind::Reversal { spec.fog } else { spec.fog + 0.035 * pos_push };
        CurveParams { gamma, x_lo, w_lo, x_hi, w_hi, d_range, fog }
    }

    pub fn layer_density(&self, x: f64, layer: usize, image_layers: usize) -> f64 {
        let k = if layer < image_layers { layer } else { 1.min(image_layers - 1) };
        knee(x, self.gamma[k], self.x_lo[k], self.w_lo[k], self.x_hi[k], self.w_hi[k])
    }
}

pub fn reversal_clear_points(spec: &FilmSpec) -> [f64; 3] {
    let mut points = [0.0; 3];
    for (k, point) in points.iter_mut().enumerate() {
        let mut lo = -1.0f64;
        let mut hi = 2.0f64;
        for _ in 0..50 {
            let mid = 0.5 * (lo + hi);
            let d = spec.d_range[k] - knee(0.0, spec.gamma[k], mid - spec.d_range[k] / spec.gamma[k], spec.toe_w[k], mid, spec.shoulder_w[k]);
            if d < spec.mid_density {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        *point = 0.5 * (lo + hi);
    }
    points
}

#[derive(Clone, Copy, Debug)]
pub struct SolvedToneCurve {
    pub gamma: f64,
    pub toe: f64,
    pub w_toe: f64,
    pub shoulder: f64,
    pub w_shoulder: f64,
    pub fog: f64,
}

impl SolvedToneCurve {
    pub fn density(&self, log_exposure: f64) -> f64 {
        self.fog + knee(log_exposure, self.gamma, self.toe, self.w_toe, self.shoulder, self.w_shoulder)
    }
}

pub fn solve_tone_curves(spec: ToneCurveSpec, grey_densities: [f64; 3]) -> [SolvedToneCurve; 3] {
    let mut out = [SolvedToneCurve { gamma: 1.0, toe: 0.0, w_toe: 0.1, shoulder: 1.0, w_shoulder: 0.1, fog: 0.0 }; 3];
    for (k, slot) in out.iter_mut().enumerate() {
        let idx = k.min(spec.channels - 1);
        let gamma = spec.gamma[idx];
        let d_max = spec.d_max[idx];
        let w_toe = spec.toe_w[idx];
        let w_shoulder = spec.shoulder_w[idx];
        let span = (d_max - spec.fog) / gamma;
        let mut lo = -3.0f64;
        let mut hi = 1.0f64;
        for _ in 0..60 {
            let mid = 0.5 * (lo + hi);
            if spec.fog + knee(0.0, gamma, mid, w_toe, mid + span, w_shoulder) > grey_densities[idx] {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let toe = 0.5 * (lo + hi);
        *slot = SolvedToneCurve { gamma, toe, w_toe, shoulder: toe + span, w_shoulder, fog: spec.fog };
    }
    out
}

#[derive(Clone)]
pub struct CurveTable {
    pub min: f32,
    pub inv_step: f32,
    pub values: Arc<Vec<f32>>,
}

impl CurveTable {
    pub fn build(min: f32, max: f32, steps: usize, f: impl Fn(f64) -> f64) -> CurveTable {
        let span = f64::from(max) - f64::from(min);
        let values: Vec<f32> = (0..=steps).map(|i| f(f64::from(min) + span * (i as f64 / steps as f64)) as f32).collect();
        CurveTable { min, inv_step: steps as f32 / (max - min), values: Arc::new(values) }
    }

    pub fn sample(&self, x: f32) -> f32 {
        let last = (self.values.len() - 2) as f32;
        let t = ((x - self.min) * self.inv_step).clamp(0.0, last + 1.0);
        let i = (t.floor() as usize).min(self.values.len() - 2);
        let frac = t - i as f32;
        self.values[i] + (self.values[i + 1] - self.values[i]) * frac
    }
}
