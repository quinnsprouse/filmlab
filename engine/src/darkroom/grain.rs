use std::sync::OnceLock;

use crate::grain::{Field, apply_fields, stills_field};
use crate::texture::{Region, Size};

use super::curves::CurveTable;
use super::{Darkroom, Stock};

pub const GRAIN_ENV_STEPS: usize = 1024;
pub const GRAIN_SEED: u32 = 1234;

fn grain_envelope(stock: Stock) -> CurveTable {
    static ENVELOPES: [OnceLock<CurveTable>; Stock::ALL.len()] = [const { OnceLock::new() }; Stock::ALL.len()];
    let build = || {
        let toe_floor = f64::from(stock.spec().grain_toe_floor);
        CurveTable::build(0.0, 1.0, GRAIN_ENV_STEPS, |fill| {
            let slow = fill * fill;
            let fast = 2.0 * fill - slow;
            let variance = 3.0 * fast * (1.0 - fast) + slow * (1.0 - slow);
            let base = toe_floor * (1.0 - fill);
            (variance + base * base).sqrt()
        })
    };
    ENVELOPES[stock.index()].get_or_init(build).clone()
}

pub struct GrainPlan {
    pub(crate) shared: Field,
    pub(crate) layers: Option<Field>,
    pub w_shared: f32,
    pub w_layer: f32,
    pub amp: [f32; 3],
    pub fog: f32,
    pub inv_d_range: [f32; 3],
    pub env_table: CurveTable,
    pub seed: u32,
}

impl GrainPlan {
    pub fn build(dark: &Darkroom, frame: Size) -> Option<GrainPlan> {
        let scale = dark.request.grain;
        if scale <= 0.0 || frame.short_edge() <= 64 {
            return None;
        }
        let spec = dark.negative.spec;
        let pixels_per_24mm = frame.short_edge() as f64 * 24.0 / f64::from(dark.request.format.short_edge_mm());
        let push = dark.request.push_stops;
        let louder = 1.0 + 0.28 * push.max(0.0) - 0.12 * (-push).max(0.0);
        let coarser = 1.0 + 0.22 * push.max(0.0);
        let size = spec.grain_size * coarser;
        let shared = stills_field(pixels_per_24mm, size, false);
        let share = if spec.image_layers > 1 { spec.grain_colour_share } else { 0.0 };
        let layers = (share > 0.0).then(|| stills_field(pixels_per_24mm, size, true));
        let w_shared = shared.kernel.sampling * (1.0 - share * share).max(0.0).sqrt();
        let w_layer = layers.as_ref().map_or(0.0, |field| field.kernel.sampling * share);
        let amp = spec.grain_layers.map(|layer| spec.grain_sigma * layer * louder * scale);
        let inv_d_range = dark.negative.d_range.map(|d| 1.0 / d.max(1e-4));
        let env_table = grain_envelope(dark.negative.stock);
        let fog = dark.negative.fog;
        Some(GrainPlan { shared, layers, w_shared, w_layer, amp, fog, inv_d_range, env_table, seed: dark.grain_seed })
    }

    pub fn apply_cpu(&self, density: &mut [[f32; 3]], frame: Size, out: Region, img_n: usize) {
        let layers = self.layers.as_ref().map(|field| (field, self.w_layer));
        apply_fields((&self.shared, self.w_shared), layers, frame, out, self.seed, density, |_, pixel, noise| {
            for (layer, value) in pixel.iter_mut().enumerate().take(img_n) {
                let fill = (*value - self.fog) * self.inv_d_range[layer];
                let sigma = self.amp[layer] * self.env_table.sample(fill);
                *value = (*value + sigma * noise[layer]).max(0.0);
            }
            if img_n == 1 {
                *pixel = [pixel[0]; 3];
            }
        });
    }
}
