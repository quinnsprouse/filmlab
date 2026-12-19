use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use crate::pyramid::blur_into;
use crate::texture::{Region, Size};

use super::stocks::{FilmSpec, Stock};

type MtfCache = HashMap<(Stock, u64), Arc<MtfPlan>>;

pub const TAIL_WEIGHTS: [f64; 3] = [0.06394397975501602, 0.3844614396248762, 0.5515945806201077];
pub const TAIL_SPREADS: [f64; 3] = [0.20161650093006048, 0.6957783110641268, 1.702613520891305];

pub fn fir_gaussian(sigma_px: f64, min_radius: usize) -> Vec<f32> {
    let r = (3.5 * sigma_px).ceil().clamp(min_radius as f64, 40.0) as usize;
    let n = 4096usize;
    let mut half = vec![0.0f64; r + 1];
    let c = -2.0 * std::f64::consts::PI * std::f64::consts::PI * sigma_px * sigma_px;
    let df = 0.5 / n as f64;
    for i in 0..n {
        let f = (i as f64 + 0.5) * df;
        let gain = (c * f * f).exp();
        let w = 2.0 * df * gain;
        half[0] += w;
        for (k, slot) in half.iter_mut().enumerate().skip(1) {
            *slot += w * (std::f64::consts::TAU * (k as f64) * f).cos();
        }
    }
    let sum = half[0] + 2.0 * half[1..].iter().sum::<f64>();
    let shift = (1.0 - sum) / (2 * r + 1) as f64;
    let mut full = vec![0.0f32; 2 * r + 1];
    let mut side_sum = 0.0f32;
    for k in 1..=r {
        let tap = (half[k] + shift) as f32;
        full[r - k] = tap;
        full[r + k] = tap;
        side_sum += tap;
    }
    full[r] = 1.0 - 2.0 * side_sum;
    full
}

pub fn spatial_gaussian(sigma_px: f64, max_radius: usize) -> Vec<f32> {
    if sigma_px <= 0.15 {
        return vec![1.0];
    }
    let r = (3.0 * sigma_px).ceil().clamp(1.0, max_radius as f64) as usize;
    let inv2s2 = -0.5 / (sigma_px * sigma_px);
    let mut raw = vec![0.0f64; 2 * r + 1];
    let mut sum = 0.0f64;
    for (i, slot) in raw.iter_mut().enumerate() {
        let d = i as isize - r as isize;
        let v = ((d * d) as f64 * inv2s2).exp();
        *slot = v;
        sum += v;
    }
    let mut full = vec![0.0f32; 2 * r + 1];
    let mut side = 0.0f32;
    for k in 1..=r {
        let tap = (raw[r + k] / sum) as f32;
        full[r - k] = tap;
        full[r + k] = tap;
        side += tap;
    }
    full[r] = 1.0 - 2.0 * side;
    full
}

pub struct MtfLayer {
    pub amps: [f32; 4],
    pub kernels: [Vec<f32>; 4],
}

pub struct MtfPlan {
    pub layers: Vec<MtfLayer>,
    pub max_radius: usize,
}

impl MtfPlan {
    pub(super) fn cached(stock: Stock, px_per_um: f64) -> Arc<MtfPlan> {
        static CACHE: LazyLock<Mutex<MtfCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));
        let key = (stock, px_per_um.to_bits());
        if let Some(hit) = CACHE.lock().unwrap().get(&key).cloned() {
            return hit;
        }
        let plan = Arc::new(Self::build(stock.spec(), px_per_um));
        let mut cache = CACHE.lock().unwrap();
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, plan.clone());
        plan
    }

    pub fn build(spec: &FilmSpec, px_per_um: f64) -> MtfPlan {
        let mut layers = Vec::with_capacity(spec.sensing_layers);
        let mut max_radius = 0usize;
        for c in 0..spec.sensing_layers {
            let k = c.min(spec.image_layers - 1);
            let w = spec.mtf_tail_w;
            let core_px = spec.mtf_core_um[k] * px_per_um;
            let tail_px = spec.mtf_tail_um[k] * px_per_um;
            let amps = [
                (1.0 - w) as f32,
                (w * TAIL_WEIGHTS[0]) as f32,
                (w * TAIL_WEIGHTS[1]) as f32,
                (w * TAIL_WEIGHTS[2]) as f32,
            ];
            let kernels = [
                fir_gaussian(core_px, 3),
                fir_gaussian(TAIL_SPREADS[0] * tail_px, 3),
                fir_gaussian(TAIL_SPREADS[1] * tail_px, 3),
                fir_gaussian(TAIL_SPREADS[2] * tail_px, 3),
            ];
            for ker in &kernels {
                max_radius = max_radius.max(ker.len() / 2);
            }
            layers.push(MtfLayer { amps, kernels });
        }
        MtfPlan { layers, max_radius }
    }

    pub(super) fn apply_cpu(&self, planes: Vec<Vec<f32>>, src_r: Region, dst_r: Region, frame: Size) -> Vec<Vec<f32>> {
        planes
            .into_iter()
            .zip(&self.layers)
            .map(|(plane, layer)| {
                let mut acc = vec![[0.0]; dst_r.w * dst_r.h];
                for (i, kernel) in layer.kernels.iter().enumerate() {
                    let amp = layer.amps[i];
                    let last = i + 1 == layer.kernels.len();
                    blur_into(plane.as_chunks::<1>().0, src_r, &mut acc, dst_r, frame, kernel, |sum, blurred| {
                        let value = amp.mul_add(blurred, sum);
                        if last { value.max(0.0) } else { value }
                    });
                }
                acc.into_flattened()
            })
            .collect()
    }
}
