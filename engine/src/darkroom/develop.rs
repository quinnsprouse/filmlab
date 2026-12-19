use rayon::prelude::*;

use crate::texture::{Region, Size};

use super::curves::{CURVE_STEPS, CurveParams, CurveTable, NEG_DOMAIN_MAX, NEG_DOMAIN_MIN, fast_log10, fast_pow, hypot_table};
use super::exposure::{layer_exposure_xyz, table_for};
use super::halation::DirPlan;
use super::spectral::{
    MID_GREY, NEGATIVE_DENSITY_MAX, SLIDE_DENSITY_MAX, ScannerCalibration, WHITE_XYZ, enlarger_lut, lookup_density_lut,
    scanner_calibration, scanner_lut,
};
use super::stocks::{ConcretePaper, FilmKind, FilmSpec, OutputMode, Stock};

fn log_exposure(exposure: f32) -> f32 {
    fast_log10(exposure * (1.0 / MID_GREY as f32))
}

fn grey_card() -> [f32; 3] {
    WHITE_XYZ.map(|v| (MID_GREY * v) as f32)
}

#[derive(Clone)]
pub struct NegativeStage {
    pub stock: Stock,
    pub spec: &'static FilmSpec,
    pub push_stops: f32,
    pub film_ev: f32,
    pub tungsten: bool,
    pub cp: CurveParams,
    pub tables: [CurveTable; 3],
    pub at_grey: [f32; 3],
    pub mismatch: [f32; 4],
    pub coupling: [[f32; 4]; 3],
    pub release: [f32; 3],
    pub power: f32,
    pub inv_gamma: [f32; 3],
    pub d_range: [f32; 3],
    pub fog: f32,
    pub ev_gain: f32,
}

fn development_tables(stock: Stock, push: f32, cp: &CurveParams) -> [CurveTable; 3] {
    use std::sync::{Mutex, OnceLock};

    type Entry = ((Stock, u32), [CurveTable; 3]);
    static CACHE: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let key = (stock, push.to_bits());
    if let Some(hit) = cache.lock().unwrap().iter().find(|(k, _)| *k == key) {
        return hit.1.clone();
    }
    let layers = stock.spec().image_layers;
    let build = |k| CurveTable::build(NEG_DOMAIN_MIN, NEG_DOMAIN_MAX, CURVE_STEPS, |x| cp.layer_density(x, k, layers));
    let tables = if layers == 1 {
        let silver = build(0);
        [silver.clone(), silver.clone(), silver]
    } else {
        [0, 1, 2].map(build)
    };
    let mut entries = cache.lock().unwrap();
    if entries.len() == 32 {
        entries.remove(0);
    }
    entries.push((key, tables.clone()));
    tables
}

impl NegativeStage {
    pub fn build(stock: Stock, film_ev: f32, push_stops: f32, tungsten: bool) -> NegativeStage {
        let spec = stock.spec();
        let cp = CurveParams::for_film(spec, f64::from(push_stops));
        let cp_zero = CurveParams::for_film(spec, 0.0);
        let tables = development_tables(stock, push_stops, &cp);
        let at_grey = [
            cp_zero.layer_density(0.0, 0, spec.image_layers) as f32,
            cp_zero.layer_density(0.0, 1, spec.image_layers) as f32,
            cp_zero.layer_density(0.0, 2, spec.image_layers) as f32,
        ];
        let mismatch = light_mismatch(stock, tungsten);
        let strength = 1.0 + 0.10 * f64::from(push_stops);
        let mut coupling = [[0.0f32; 4]; 3];
        for (dst_row, src_row) in coupling.iter_mut().zip(spec.interimage.iter()) {
            for (dst, &src) in dst_row.iter_mut().zip(src_row.iter()) {
                *dst = (src * strength) as f32;
            }
        }
        let release = spec.interimage_release.map(|v| v as f32);
        let inv_gamma = cp.gamma.map(|g| (1.0 / g) as f32);
        let d_range = cp.d_range.map(|v| v as f32);
        NegativeStage {
            stock,
            spec,
            push_stops,
            film_ev,
            tungsten,
            cp,
            tables,
            at_grey,
            mismatch,
            coupling,
            release,
            power: spec.interimage_density_power as f32,
            inv_gamma,
            d_range,
            fog: cp.fog as f32,
            ev_gain: 2.0f32.powf(film_ev),
        }
    }

    pub fn develop_point_xyz(&self, xyz: [f32; 3]) -> [f32; 3] {
        let table = table_for(self.stock, self.tungsten);
        self.develop_layers(layer_exposure_xyz(xyz, table))
    }

    pub(super) fn develop_layers(&self, raw: [f32; 4]) -> [f32; 3] {
        let mut log_e = [0.0f32; 4];
        for j in 0..self.spec.sensing_layers {
            log_e[j] = log_exposure((raw[j] * self.ev_gain).max(1e-7));
        }
        self.develop_log_exposure(log_e)
    }

    fn first_density(&self, layer: usize, log_exposure: f32) -> f32 {
        let curve = if layer < self.spec.image_layers { layer } else { 1.min(self.spec.image_layers - 1) };
        self.tables[curve].sample(log_exposure - self.mismatch[layer])
    }

    fn interimage_shift(&self, layer: usize, first: f32, spread: &[f32]) -> f32 {
        let mut shift = 0.0;
        for (other, &density) in spread.iter().enumerate() {
            let coupling = self.coupling[layer][other];
            if other == layer || coupling == 0.0 {
                continue;
            }
            let difference = first - density;
            let release = self.release[layer] * hypot_table().sample(difference.abs());
            shift += coupling * (difference + release);
        }
        if self.power != 0.0 && shift != 0.0 {
            shift *= fast_pow(first.max(1e-3) / self.at_grey[layer], self.power);
        }
        shift
    }

    fn final_density(&self, layer: usize, log_exposure: f32, first: f32, spread: &[f32], edge: f32) -> f32 {
        let shift = self.interimage_shift(layer, first, spread) + edge * (first - spread[layer]);
        self.tables[layer].sample(log_exposure + shift * self.inv_gamma[layer]) + self.fog
    }

    pub fn develop_log_exposure(&self, log_e: [f32; 4]) -> [f32; 3] {
        let img_n = self.spec.image_layers;
        let mut first = [0.0; 4];
        let first = &mut first[..self.spec.sensing_layers];
        for (layer, value) in first.iter_mut().enumerate() {
            *value = self.first_density(layer, log_e[layer]);
        }
        let mut density = [0.0; 3];
        for i in 0..img_n {
            density[i] = self.final_density(i, log_e[i], first[i], first, 0.0);
        }
        if img_n == 1 {
            [density[0]; 3]
        } else {
            density
        }
    }

    pub(super) fn develop_spatial(&self, mut planes: Vec<Vec<f32>>, dir: &DirPlan, src: Region, out: Region, frame: Size) -> Vec<[f32; 3]> {
        let mut spreads = Vec::with_capacity(planes.len());
        for (layer, plane) in planes.iter_mut().enumerate() {
            let first = plane.par_iter_mut().map(|value| {
                *value = log_exposure(*value);
                [self.first_density(layer, *value)]
            }).collect();
            spreads.push(dir.spread_cpu(first, src, out, frame));
        }

        let mut density = vec![[0.0; 3]; out.w * out.h];
        density.par_chunks_mut(out.w.max(1)).enumerate().for_each(|(j, row)| {
            let start = (out.y + j - src.y) * src.w + (out.x - src.x);
            let mut spread = [0.0; 4];
            let spread = &mut spread[..spreads.len()];
            for (i, dst) in row.iter_mut().enumerate() {
                for (value, plane) in spread.iter_mut().zip(&spreads) {
                    *value = plane[j * out.w + i];
                }
                for layer in 0..self.spec.image_layers {
                    let log_e = planes[layer][start + i];
                    let first = self.first_density(layer, log_e);
                    dst[layer] = self.final_density(layer, log_e, first, spread, dir.edge);
                }
                if self.spec.image_layers == 1 {
                    *dst = [dst[0]; 3];
                }
            }
        });
        density
    }
}

pub fn light_mismatch(stock: Stock, tungsten: bool) -> [f32; 4] {
    let spec = stock.spec();
    let balance_tungsten = spec.balance_kelvin.is_some();
    if tungsten == balance_tungsten {
        return [0.0; 4];
    }
    let card = grey_card();
    let seen = layer_exposure_xyz(card, table_for(stock, tungsten));
    let aimed = layer_exposure_xyz(card, table_for(stock, balance_tungsten));
    let n = spec.sensing_layers;
    let mut off = [0.0f64; 4];
    let mut mean = 0.0f64;
    for j in 0..n {
        off[j] = f64::from(seen[j]).log10() - f64::from(aimed[j]).log10();
        mean += off[j];
    }
    mean /= n as f64;
    let mut max_abs = 0.0f64;
    for slot in off.iter_mut().take(n) {
        *slot -= mean;
        max_abs = max_abs.max(slot.abs());
    }
    if max_abs < 1e-4 {
        [0.0; 4]
    } else {
        off.map(|v| v as f32)
    }
}

#[derive(Clone, Copy)]
pub struct GreyCard {
    pub record: [f32; 3],
    pub light: [f32; 3],
}

pub fn callier_of(spec: &FilmSpec, mode: OutputMode) -> f32 {
    match mode.scanner() {
        Some(sc) => sc.spec().callier as f32,
        None => spec.callier as f32,
    }
}

pub fn calibrate_grey_card(
    stock: Stock,
    paper: Option<ConcretePaper>,
    mode: OutputMode,
    film_ev: f32,
    push_stops: f32,
    tungsten: bool,
) -> GreyCard {
    let spec = stock.spec();
    let card = grey_card();
    let balance_tungsten = spec.balance_kelvin.is_some();
    let scan_cal: Option<ScannerCalibration> = mode.scanner().map(|sc| scanner_calibration(stock, paper, sc));

    let eval_at = |is_tungsten: bool| -> ([f64; 3], [f64; 3]) {
        let neg = NegativeStage::build(stock, film_ev, push_stops, is_tungsten);
        let d = neg.develop_point_xyz(card);
        match spec.kind {
            FilmKind::Negative => {
                let p = paper.unwrap_or(ConcretePaper::Endura);
                let lut = match mode.scanner() {
                    Some(sc) => scanner_lut(stock, Some(p), sc),
                    None => enlarger_lut(stock, p),
                };
                let light = lookup_density_lut(&lut, NEGATIVE_DENSITY_MAX as f32, d);
                let rec = match &scan_cal {
                    Some(cal) => cal.record(light).map(|v| -v),
                    None => light,
                };
                (rec.map(f64::from), light.map(f64::from))
            }
            FilmKind::Bw => {
                let c = -f64::from(callier_of(spec, mode)) * f64::from(d[0]);
                ([c, c, c], [c, c, c])
            }
            FilmKind::Reversal => {
                let r = [
                    neg.cp.d_range[0] - f64::from(d[0]),
                    neg.cp.d_range[1] - f64::from(d[1]),
                    neg.cp.d_range[2] - f64::from(d[2]),
                ];
                (r, r)
            }
        }
    };

    let (rec_scene, light_scene) = eval_at(tungsten);
    let (rec_bal, _) = if tungsten == balance_tungsten { (rec_scene, light_scene) } else { eval_at(balance_tungsten) };
    let mut cast = [rec_scene[0] - rec_bal[0], rec_scene[1] - rec_bal[1], rec_scene[2] - rec_bal[2]];
    let n = spec.image_layers;
    let cast_mean = cast[..n].iter().sum::<f64>() / n as f64;
    for slot in cast.iter_mut().take(n) {
        *slot -= cast_mean;
    }
    let rb = cast[0] - cast[n - 1];
    let mut record = [0.0f32; 3];
    for (c, slot) in record.iter_mut().enumerate() {
        let idx = c.min(n - 1);
        *slot = (rec_scene[idx] - spec.cast_keep * cast[idx] - spec.cast_lean[idx] * rb) as f32;
    }
    GreyCard { record, light: light_scene.map(|v| v as f32) }
}

pub fn slide_card_record(stock: Stock, mode: OutputMode, grey_record: [f32; 3]) -> Option<([f32; 3], ScannerCalibration)> {
    let sc = mode.scanner()?;
    let spec = stock.spec();
    let lut = scanner_lut(stock, None, sc);
    let cal = scanner_calibration(stock, None, sc);
    let d = grey_record.map(|g| g + spec.d_min as f32);
    let card_light = lookup_density_lut(&lut, SLIDE_DENSITY_MAX as f32, d);
    Some((cal.record(card_light), cal))
}
