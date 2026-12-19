use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use crate::film::CubeLut;

use super::curves::{CURVE_STEPS, CurveTable, TONE_DOMAIN_MAX, TONE_DOMAIN_MIN, fast_exp10, fast_pow, solve_tone_curves, tanh_table};
use super::spectral::{
    PRINT_DENSITY_MAX, SLIDE_DENSITY_MAX, SRGB_TO_XYZ, SilverToneTable, WHITE_XYZ, colorimetry, grey_card_densities,
    lookup_density_lut, mul3, mul3_f32, paper_tint, print_view_lut, slide_view_lut,
};
use super::stocks::{ConcretePaper, FilmKind, OutputMode, ScannerId, Stock, ToneCurveSpec};

#[derive(Clone)]
pub struct PrintStage {
    pub kind: FilmKind,
    pub mode: OutputMode,
    pub paper: Option<ConcretePaper>,
    pub tone_tables: [CurveTable; 3],
    pub view_lut: Option<Arc<CubeLut>>,
    pub silver_table: Option<SilverToneTable>,
    pub paper_tint: [f32; 3],
    pub white: f32,
    pub glare: f32,
    pub dye_mix: f32,
    pub d_min: f32,
    pub scan_gain: f32,
    pub projection_flare: f32,
    pub xyz_to_srgb: [[f32; 3]; 3],
    pub srgb_to_xyz: [[f32; 3]; 3],
    pub xyz_to_rec2020: [[f32; 3]; 3],
    pub srgb_to_rec2020: [[f32; 3]; 3],
}

fn tone_tables(tone: ToneCurveSpec, grey: [f64; 3]) -> [CurveTable; 3] {
    let curves = solve_tone_curves(tone, grey);
    let build = |k: usize| CurveTable::build(TONE_DOMAIN_MIN, TONE_DOMAIN_MAX, CURVE_STEPS, |x| curves[k].density(x));
    if tone.channels == 1 {
        let silver = build(0);
        [silver.clone(), silver.clone(), silver]
    } else {
        [0, 1, 2].map(build)
    }
}

impl PrintStage {
    pub fn build(stock: Stock, paper: Option<ConcretePaper>, mode: OutputMode) -> Self {
        type Stages = HashMap<(Stock, Option<ConcretePaper>, OutputMode), PrintStage>;
        static STAGES: LazyLock<Mutex<Stages>> = LazyLock::new(Default::default);
        let key = (stock, paper, mode);
        if let Some(stage) = STAGES.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return stage.clone();
        }
        let prepared = Self::prepare(stock, paper, mode);
        STAGES.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_insert(prepared).clone()
    }

    fn prepare(stock: Stock, paper: Option<ConcretePaper>, mode: OutputMode) -> Self {
        let film = stock.spec();
        let col = colorimetry();
        let scanner = mode.scanner().map(ScannerId::spec);
        let surface = match (scanner, film.kind) {
            (Some(_), _) | (_, FilmKind::Reversal) => None,
            (None, FilmKind::Negative) => Some(paper.unwrap_or(ConcretePaper::Endura)),
            (None, FilmKind::Bw) => Some(paper.unwrap_or(ConcretePaper::Fiber)),
        };
        let tone_tables = if let Some(p) = surface {
            tone_tables(p.spec().tone, grey_card_densities(p))
        } else {
            let tone = scanner.map_or_else(|| ConcretePaper::Endura.spec().tone, |s| s.tone_for(film.kind));
            tone_tables(tone, [tone.mid_density; 3])
        };
        let view_lut = match film.kind {
            FilmKind::Reversal => Some(slide_view_lut()),
            FilmKind::Negative => surface.or_else(|| scanner.map(|s| s.dye_set)).map(print_view_lut),
            FilmKind::Bw => None,
        };
        let (white, glare) = match (scanner, surface) {
            (Some(s), _) => (s.white, s.black_flare),
            (_, Some(p)) => (p.spec().white as f32, p.spec().glare as f32),
            (None, None) => (0.99, film.projection_flare),
        };

        Self {
            kind: film.kind,
            mode,
            paper,
            tone_tables,
            view_lut,
            silver_table: surface.filter(|_| film.kind == FilmKind::Bw).map(SilverToneTable::build),
            paper_tint: surface.map_or([1.0; 3], paper_tint),
            white,
            glare,
            dye_mix: scanner.map_or(0.0, |s| s.dye_mix),
            d_min: film.d_min as f32,
            scan_gain: film.scan_gain,
            projection_flare: film.projection_flare,
            xyz_to_srgb: col.xyz_to_srgb.map(|r| r.map(|v| v as f32)),
            srgb_to_xyz: SRGB_TO_XYZ.map(|r| r.map(|v| v as f32)),
            xyz_to_rec2020: col.xyz_to_rec2020.map(|r| r.map(|v| v as f32)),
            srgb_to_rec2020: mul3(col.xyz_to_rec2020, SRGB_TO_XYZ).map(|r| r.map(|v| v as f32)),
        }
    }

    fn tone_density(&self, record: [f32; 3]) -> [f32; 3] {
        std::array::from_fn(|c| self.tone_tables[c].sample(record[c]))
    }

    pub fn eval_xyz(&self, graded: [f32; 3], slide_grey: [f32; 3], slide_scanner_about_card: [f32; 3]) -> [f32; 3] {
        let white_xyz = WHITE_XYZ.map(|v| v as f32);
        if self.mode.scanner().is_some() {
            let linear_srgb = self.eval_scanner_srgb(graded, slide_scanner_about_card);
            return mul3_f32(self.srgb_to_xyz, linear_srgb);
        }
        if self.kind == FilmKind::Reversal {
            let mut sd = [0.0f32; 3];
            for c in 0..3 {
                sd[c] = (graded[c] + slide_grey[c]).clamp(0.0, SLIDE_DENSITY_MAX as f32 - 1e-3) + self.d_min;
            }
            let lut = self.view_lut.as_deref().unwrap();
            let log_rel = lookup_density_lut(lut, SLIDE_DENSITY_MAX as f32, sd);
            let tanh = tanh_table();
            let knee = 0.80f32;
            let one_minus_knee = 1.0 - knee;
            let one_minus_flare = 1.0 - self.projection_flare;
            let mut out = [0.0f32; 3];
            for c in 0..3 {
                let mut v = fast_exp10(log_rel[c] + self.scan_gain);
                if v > knee {
                    v = knee + one_minus_knee * tanh.sample((v - knee) / one_minus_knee);
                }
                let about_w = 0.99 * (one_minus_flare * v + self.projection_flare);
                out[c] = about_w * white_xyz[c];
            }
            return out;
        }
        let rel = if let Some(silver) = &self.silver_table {
            silver.relative_xyz(self.tone_tables[0].sample(graded[0]))
        } else {
            let lut = self.view_lut.as_deref().unwrap();
            lookup_density_lut(lut, PRINT_DENSITY_MAX as f32, self.tone_density(graded)).map(fast_exp10)
        };
        let one_minus_glare = 1.0 - self.glare;
        let mut xyz = [0.0f32; 3];
        for c in 0..3 {
            let t = self.paper_tint[c];
            let on_paper = self.white * (((one_minus_glare * rel[c]) * t) + ((self.glare * t) * t));
            xyz[c] = on_paper * white_xyz[c];
        }
        xyz
    }

    pub fn eval_linear_srgb(&self, graded: [f32; 3], slide_grey: [f32; 3], slide_scanner_about_card: [f32; 3]) -> [f32; 3] {
        if self.mode.scanner().is_some() {
            return self.eval_scanner_srgb(graded, slide_scanner_about_card).map(|v| v.clamp(0.0, 1.0));
        }
        let xyz = self.eval_xyz(graded, slide_grey, slide_scanner_about_card);
        compress_into_srgb(mul3_f32(self.xyz_to_srgb, xyz)).map(|v| v.clamp(0.0, 1.0))
    }

    pub fn eval_linear_rec2020(&self, graded: [f32; 3], slide_grey: [f32; 3], slide_scanner_about_card: [f32; 3]) -> [f32; 3] {
        if self.mode.scanner().is_some() {
            let lin_srgb = self.eval_scanner_srgb(graded, slide_scanner_about_card).map(|v| v.clamp(0.0, 1.0));
            return mul3_f32(self.srgb_to_rec2020, lin_srgb);
        }
        let xyz = self.eval_xyz(graded, slide_grey, slide_scanner_about_card);
        mul3_f32(self.xyz_to_rec2020, xyz)
    }

    fn eval_scanner_srgb(&self, graded: [f32; 3], slide_scanner_about_card: [f32; 3]) -> [f32; 3] {
        let record = if self.kind == FilmKind::Reversal { slide_scanner_about_card } else { graded };
        let one_minus_glare = 1.0 - self.glare;
        if self.kind == FilmKind::Bw {
            let p = fast_exp10(-self.tone_tables[0].sample(record[0]));
            let v = self.white * (one_minus_glare * p + self.glare);
            return [v, v, v];
        }
        let d = self.tone_density(record);
        let mut passed = d.map(|v| fast_exp10(-v));
        if let Some(lut) = &self.view_lut
            && self.dye_mix > 0.0
        {
            let dmax = if self.kind == FilmKind::Reversal { SLIDE_DENSITY_MAX as f32 } else { PRINT_DENSITY_MAX as f32 };
            let log_rel = lookup_density_lut(lut, dmax, d.map(|v| v.max(0.0)));
            let dyed_xyz = std::array::from_fn(|c| fast_exp10(log_rel[c]) * WHITE_XYZ[c] as f32);
            let dyed = compress_into_srgb(mul3_f32(self.xyz_to_srgb, dyed_xyz)).map(|v| v.max(1e-6));
            let a = 1.0 - self.dye_mix;
            let b = self.dye_mix;
            for c in 0..3 {
                passed[c] = fast_pow(passed[c], a) * fast_pow(dyed[c], b);
            }
        }
        passed.map(|p| self.white * (one_minus_glare * p + self.glare))
    }
}

pub fn compress_into_srgb(linear: [f32; 3]) -> [f32; 3] {
    let luma = (0.2126729 * linear[0] + 0.7151522 * linear[1] + 0.0721750 * linear[2]).max(1e-7);
    let lowest = linear[0].min(linear[1]).min(linear[2]);
    let reach = (luma - lowest) / luma;
    let knee = 0.82f32;
    let one_minus_knee = 1.0 - knee;
    let limited = if reach > knee {
        let over = (reach - knee) / one_minus_knee;
        knee + one_minus_knee * tanh_table().sample(over)
    } else {
        reach
    };
    let keep = if reach > 1e-6 { limited / reach } else { 1.0 };
    [
        luma + (linear[0] - luma) * keep,
        luma + (linear[1] - luma) * keep,
        luma + (linear[2] - luma) * keep,
    ]
}

pub fn srgb_encode(linear: f32) -> f32 {
    let v = linear.clamp(0.0, 1.0);
    if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

pub fn scanner_of(mode: OutputMode) -> Option<ScannerId> {
    mode.scanner()
}
