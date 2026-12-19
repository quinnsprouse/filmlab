pub mod curves;
pub mod depth;
pub mod develop;
pub mod exposure;
mod grain;
pub mod halation;
pub mod meter;
pub mod mtf;
pub mod optics;
pub mod pack;
pub mod print;
mod sampling;
pub mod semantics;
pub mod spectral;
pub mod stocks;

use std::sync::Arc;

use rayon::prelude::*;

use crate::film::{CubeLut, Light, Scene, Textured, Toned, next_id};
use crate::texture::{Region, Size};

pub use self::depth::{DepthField, DepthMap};
use self::depth::apply_depth_scene_cpu;
use self::develop::{GreyCard, NegativeStage, calibrate_grey_card, callier_of, slide_card_record};
use self::exposure::{expose_planes, layer_exposure_rec2020, rec2020_to_xyz_f32, table_for};
pub use self::grain::{GRAIN_ENV_STEPS, GRAIN_SEED, GrainPlan};
use self::halation::{DirPlan, HalationPlan};
use self::meter::{MeterSpec, meter_for_highlights};
pub use self::meter::PrintMeter;
use self::mtf::MtfPlan;
pub use self::optics::BloomField;
use self::optics::{OpticsPlan, apply_optics_cpu};
use self::print::PrintStage;
pub(crate) use self::sampling::MeterGrid;
pub use self::sampling::clear_scan_cache;
use self::sampling::ScanWeights;
pub use self::semantics::{Face, SceneSemantics, SemanticKind, SemanticPlane, TIER_EMBEDDED, TIER_SAM3, TIER_VISION};
use self::spectral::{
    NEGATIVE_DENSITY_MAX, SLIDE_DENSITY_MAX, ScannerCalibration, enlarger_lut, lab_of_xyz, lookup_density_lut,
    scanner_calibration, scanner_lut,
};
pub use self::stocks::{ConcretePaper, FilmKind, Format, OutputMode, Paper, PhysicalRequest, ScannerId, Stock};

const LOG10_2: f32 = std::f32::consts::LOG10_2;
pub struct SpatialPlan {
    pub optics: OpticsPlan,
    pub mtf: Arc<MtfPlan>,
    pub halation: HalationPlan,
    pub dir: DirPlan,
    pub grain: Option<GrainPlan>,
    pub total_margin: usize,
}

impl SpatialPlan {
    pub fn build(dark: &Darkroom, frame: Size) -> SpatialPlan {
        SpatialPlan { grain: GrainPlan::build(dark, frame), ..Self::before_grain(dark, frame) }
    }

    fn before_grain(dark: &Darkroom, frame: Size) -> SpatialPlan {
        let spec = dark.negative.spec;
        let format_mm = dark.request.format.short_edge_mm();
        let px_per_um = frame.short_edge() as f64 / (f64::from(format_mm) * 1000.0);
        let optics = OpticsPlan::build(frame, format_mm, dark.request.lens_character);
        let mtf = MtfPlan::cached(dark.negative.stock, px_per_um);
        let halation = HalationPlan::build(spec, px_per_um, dark.request.halation, dark.negative.mismatch);
        let dir = DirPlan::build(spec, px_per_um);
        let total_margin = optics.margin + mtf.max_radius + halation.reach + dir.reach;
        SpatialPlan { optics, mtf, halation, dir, grain: None, total_margin }
    }
}

pub struct Darkroom {
    pub request: PhysicalRequest,
    pub grain_seed: u32,
    pub light: Light,
    pub paper: Option<ConcretePaper>,
    pub effective_film_ev: f32,
    pub negative: NegativeStage,
    pub grey: GreyCard,
    pub read_lut: Option<Arc<CubeLut>>,
    pub scan_cal: Option<ScannerCalibration>,
    pub slide_card_rec: [f32; 3],
    pub print: PrintStage,
    pub to_xyz: [[f32; 3]; 3],
    pub stops_per_log: f32,
    pub bloom: Option<Arc<BloomField>>,
    pub depth: Option<Arc<DepthField>>,
    pub semantics: Option<Arc<SceneSemantics>>,
    pub sem_frame_to_norm: [f64; 6],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct DarkroomBaseKey {
    stock: Stock,
    paper: Option<ConcretePaper>,
    output_mode: OutputMode,
    effective_film_ev: u32,
    push_stops: u32,
    tungsten: bool,
    print_to_grey_card: bool,
}

#[derive(Clone)]
struct DarkroomBase {
    negative: NegativeStage,
    grey: GreyCard,
    read_lut: Option<Arc<CubeLut>>,
    scan_cal: Option<ScannerCalibration>,
    slide_card_rec: [f32; 3],
    print: PrintStage,
    to_xyz: [[f32; 3]; 3],
    stops_per_log: f32,
}

fn cached_darkroom_base(request: PhysicalRequest, effective_film_ev: f32) -> Arc<DarkroomBase> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<DarkroomBaseKey, Arc<DarkroomBase>>>> = OnceLock::new();
    let stock = request.stock;
    let paper = stock.resolve_paper(request.paper);
    let tungsten = stock == Stock::CineStill800T && request.tungsten_filter;
    let key = DarkroomBaseKey {
        stock,
        paper,
        output_mode: request.output_mode,
        effective_film_ev: effective_film_ev.to_bits(),
        push_stops: request.push_stops.to_bits(),
        tungsten,
        print_to_grey_card: request.print_to_grey_card,
    };
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock()
        && let Some(hit) = guard.get(&key)
    {
        return hit.clone();
    }
    let spec = stock.spec();
    let negative = NegativeStage::build(stock, effective_film_ev, request.push_stops, tungsten);
    let ref_ev = if request.print_to_grey_card { effective_film_ev } else { 0.0 };
    let ref_push = if request.print_to_grey_card { request.push_stops } else { 0.0 };
    let grey = calibrate_grey_card(stock, paper, request.output_mode, ref_ev, ref_push, tungsten);

    let (read_lut, scan_cal, slide_card_rec) = match spec.kind {
        FilmKind::Negative => {
            let p = paper.unwrap_or(ConcretePaper::Endura);
            match request.output_mode.scanner() {
                Some(sc) => (Some(scanner_lut(stock, Some(p), sc)), Some(scanner_calibration(stock, Some(p), sc)), [0.0; 3]),
                None => (Some(enlarger_lut(stock, p)), None, [0.0; 3]),
            }
        }
        FilmKind::Bw => (None, None, [0.0; 3]),
        FilmKind::Reversal => match slide_card_record(stock, request.output_mode, grey.record) {
            Some((card_rec, cal)) => {
                let sc = request.output_mode.scanner().unwrap();
                (Some(scanner_lut(stock, None, sc)), Some(cal), card_rec)
            }
            None => (None, None, [0.0; 3]),
        },
    };

    let mean_gamma = if spec.image_layers == 1 {
        negative.cp.gamma[0] as f32
    } else {
        ((negative.cp.gamma[0] + negative.cp.gamma[1] + negative.cp.gamma[2]) / 3.0) as f32
    };
    let stops_per_log = match spec.kind {
        FilmKind::Bw => -1.0 / (LOG10_2 * mean_gamma * callier_of(spec, request.output_mode)),
        FilmKind::Negative | FilmKind::Reversal => -1.0 / (LOG10_2 * mean_gamma),
    };

    let print = PrintStage::build(stock, paper, request.output_mode);
    let to_xyz = rec2020_to_xyz_f32();
    let built = Arc::new(DarkroomBase { negative, grey, read_lut, scan_cal, slide_card_rec, print, to_xyz, stops_per_log });
    if let Ok(mut guard) = map.lock() {
        if guard.len() >= 16 {
            guard.clear();
        }
        guard.insert(key, built.clone());
    }
    built
}

const MANUAL_PRINT_SCAN_KEY: &str = "phys-manual-print";

impl Darkroom {
    pub fn depth_active(&self) -> bool {
        self.depth.is_some() && self.request.depth_sculpt > 0.0
    }

    pub fn new(request: PhysicalRequest, light: Light, slide_highlight_ev: f32) -> Darkroom {
        let paper = request.stock.resolve_paper(request.paper);
        let effective_film_ev = request.film_ev + slide_highlight_ev;
        let base = cached_darkroom_base(request, effective_film_ev);
        Darkroom {
            request,
            grain_seed: GRAIN_SEED,
            light,
            paper,
            effective_film_ev,
            negative: base.negative.clone(),
            grey: base.grey,
            read_lut: base.read_lut.clone(),
            scan_cal: base.scan_cal.clone(),
            slide_card_rec: base.slide_card_rec,
            print: base.print.clone(),
            to_xyz: base.to_xyz,
            stops_per_log: base.stops_per_log,
            bloom: None,
            depth: None,
            semantics: None,
            sem_frame_to_norm: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
        }
    }

    pub fn for_scene(request: PhysicalRequest, light: Light, scene: &Scene) -> Darkroom {
        Darkroom::for_scene_with_depth(request, light, scene, None)
    }

    pub fn for_scene_with_depth(request: PhysicalRequest, light: Light, scene: &Scene, depth: Option<Arc<DepthField>>) -> Darkroom {
        Darkroom::for_scene_with_context(request, light, scene, depth, None, [1.0, 0.0, 0.0, 0.0, 1.0, 0.0])
    }

    pub fn for_scene_with_context(
        request: PhysicalRequest,
        light: Light,
        scene: &Scene,
        depth: Option<Arc<DepthField>>,
        semantics: Option<Arc<SceneSemantics>>,
        sem_frame_to_norm: [f64; 6],
    ) -> Darkroom {
        let bloom = BloomField::build(scene, request.format.short_edge_mm(), request.lens_character).map(Arc::new);
        Darkroom::for_scene_with_cached(request, light, scene, bloom, depth, semantics, sem_frame_to_norm)
    }

    pub fn for_scene_with_cached(
        request: PhysicalRequest,
        light: Light,
        scene: &Scene,
        bloom: Option<Arc<BloomField>>,
        depth: Option<Arc<DepthField>>,
        semantics: Option<Arc<SceneSemantics>>,
        sem_frame_to_norm: [f64; 6],
    ) -> Darkroom {
        let slide_ev = if request.stock.spec().kind == FilmKind::Reversal && request.auto_print && scene.region.w.min(scene.region.h) > 64 {
            let to_xyz = rec2020_to_xyz_f32();
            let ys: Vec<f32> = MeterGrid::new(scene.region)
                .indices()
                .map(|i| {
                    let c = scene.rgb[i];
                    to_xyz[1][0] * c[0] + to_xyz[1][1] * c[1] + to_xyz[1][2] * c[2]
                })
                .collect();
            meter_for_highlights(&ys)
        } else {
            0.0
        };
        let mut dark = Darkroom::new(request, light, slide_ev);
        dark.bloom = bloom;
        dark.depth = depth;
        dark.semantics = semantics;
        dark.sem_frame_to_norm = sem_frame_to_norm;
        dark
    }

    pub fn margin(&self, frame: Size) -> usize {
        if frame.short_edge() <= 64 {
            return 0;
        }
        SpatialPlan::before_grain(self, frame).total_margin
    }

    fn negative_key(&self) -> String {
        let r = &self.request;
        let bloom = self.bloom.as_ref().map_or(0, |b| b.id);
        let depth = self.depth.as_ref().map_or(0, |d| d.id);
        format!(
            "phys-neg:{:?}:{:?}:{}:{}:{}:{}:{}:{}:{bloom}:{depth}",
            r.stock, r.format, self.effective_film_ev, r.push_stops, self.negative.tungsten, r.halation, r.lens_character, r.depth_sculpt
        )
    }

    pub fn pre_grain_key(&self, scene_id: u64, out: Region) -> String {
        format!("phys-pre:{scene_id}:{out:?}:{}", self.negative_key())
    }

    pub fn textured_key(&self) -> String {
        format!("{}:{}:{}", self.negative_key(), self.request.grain, self.grain_seed)
    }

    pub fn scan_key(&self) -> String {
        if self.request.auto_print { self.printed_negative_key() } else { MANUAL_PRINT_SCAN_KEY.to_string() }
    }

    fn printed_negative_key(&self) -> String {
        let r = &self.request;
        let sem_id = self.semantics.as_ref().map_or(0, |s| s.id);
        format!("{}:{:?}:{:?}:{}:{}:{sem_id}", self.textured_key(), self.paper, r.output_mode, r.auto_print, r.print_to_grey_card)
    }

    pub fn toned_key(&self) -> String {
        let r = &self.request;
        format!("{}:{}:{}:{:?}:{:?}", self.printed_negative_key(), r.enlarger_ev, r.paper_grade, r.enlarger_cmy, self.light)
    }

    pub fn textured(&self, scene: &Scene, out: Region) -> Textured {
        self.textured_in_slot(scene, out, Some(0))
    }

    pub fn textured_in_slot(&self, scene: &Scene, out: Region, keep_slot: Option<usize>) -> Textured {
        if let Some(gpu) = crate::gpu::darkroom_textured_in_slot(self, scene, out, keep_slot) {
            return gpu;
        }
        self.textured_on_cpu(scene, out)
    }

    pub fn textured_on_cpu(&self, scene: &Scene, out: Region) -> Textured {
        if scene.frame.short_edge() <= 64 {
            return self.textured_point_cpu(scene, out);
        }
        self.textured_spatial_cpu(scene, out)
    }

    fn textured_point_cpu(&self, scene: &Scene, out: Region) -> Textured {
        let r = scene.region;
        let table = table_for(self.request.stock, self.negative.tungsten);
        let mut rgb = vec![[0.0f32; 3]; out.w * out.h];
        rgb.par_chunks_mut(out.w.max(1)).enumerate().for_each(|(j, row)| {
            let sy = (out.y + j).saturating_sub(r.y);
            let src_row = &scene.rgb[sy * r.w..][..r.w];
            for (i, dst) in row.iter_mut().enumerate() {
                let sx = (out.x + i).saturating_sub(r.x);
                let raw = layer_exposure_rec2020(src_row[sx], self.to_xyz, table);
                *dst = self.negative.develop_layers(raw);
            }
        });
        Textured { id: next_id(), region: out, rgb, gpu: false, lumas: None, frame: scene.frame }
    }

    fn textured_spatial_cpu(&self, scene: &Scene, out: Region) -> Textured {
        let frame = scene.frame;
        let plan = SpatialPlan::build(self, frame);
        let r_dir = out.grown(plan.dir.reach, frame);
        let r_hal = r_dir.grown(plan.halation.reach, frame);
        let r_mtf = r_hal.grown(plan.mtf.max_radius, frame);

        let mut light = apply_optics_cpu(&scene.rgb, scene.region, r_mtf, frame, &plan.optics, self.bloom.as_deref());
        if let Some(field) = self.depth.as_ref().filter(|_| self.request.depth_sculpt > 0.0) {
            apply_depth_scene_cpu(&mut light, r_mtf, frame, field, self.request.depth_sculpt);
        }
        let table = table_for(self.request.stock, self.negative.tungsten);
        let img_n = self.negative.spec.image_layers;
        let exposed = expose_planes(&light, self.to_xyz, table, self.negative.ev_gain);
        drop(light);
        let after_mtf = plan.mtf.apply_cpu(exposed, r_mtf, r_hal, frame);
        let after_hal = plan.halation.apply_cpu(after_mtf, r_hal, r_dir, frame);

        let mut density = self.negative.develop_spatial(after_hal, &plan.dir, r_dir, out, frame);
        if let Some(g) = &plan.grain {
            g.apply_cpu(&mut density, frame, out, img_n);
        }
        Textured { id: next_id(), region: out, rgb: density, gpu: false, lumas: None, frame }
    }

    fn about_grey(&self, density: [f32; 3]) -> [f32; 3] {
        match self.negative.spec.kind {
            FilmKind::Negative => {
                let lut = self.read_lut.as_deref().unwrap();
                let light = lookup_density_lut(lut, NEGATIVE_DENSITY_MAX as f32, density);
                let rec = match &self.scan_cal {
                    Some(cal) => cal.record(light).map(|v| -v),
                    None => light,
                };
                [rec[0] - self.grey.record[0], rec[1] - self.grey.record[1], rec[2] - self.grey.record[2]]
            }
            FilmKind::Bw => {
                let c = -callier_of(self.negative.spec, self.request.output_mode) * density[0] - self.grey.record[0];
                [c, c, c]
            }
            FilmKind::Reversal => [
                self.negative.d_range[0] - density[0] - self.grey.record[0],
                self.negative.d_range[1] - density[1] - self.grey.record[1],
                self.negative.d_range[2] - density[2] - self.grey.record[2],
            ],
        }
    }

    pub fn scan(&self, textured: &Textured) -> Option<PrintMeter> {
        let len = textured.region.w * textured.region.h;
        if !self.request.auto_print || len == 0 {
            return Some(PrintMeter::default());
        }
        let grid = MeterGrid::new(textured.region);
        let spec = self.negative.spec;
        let is_bw = spec.kind == FilmKind::Bw;
        let headroom = match spec.kind {
            FilmKind::Negative => 3.0,
            FilmKind::Bw => 2.3,
            FilmKind::Reversal => 1.5,
        };
        let colour: Vec<[f32; 3]> = if textured.gpu {
            crate::gpu::darkroom_samples(self, textured, grid)?
        } else {
            grid.indices().map(|i| self.about_grey(textured.rgb[i])).collect()
        };
        let stops: Vec<f64> = colour
            .iter()
            .map(|&ag| {
                let level = if is_bw { ag[0] } else { 0.25 * ag[0] + 0.55 * ag[1] + 0.20 * ag[2] };
                f64::from(level * self.stops_per_log)
            })
            .collect();
        let weights = ScanWeights::cached(self, grid, textured.frame);
        let semantics = weights.semantics.as_ref();
        let spec_meter = MeterSpec {
            channels: spec.image_layers,
            balance_keep: spec.balance_keep,
            headroom_stops: headroom,
            is_reversal: spec.kind == FilmKind::Reversal,
        };
        let (legacy, mut meter) = PrintMeter::measure_pair(&stops, &colour, &weights.depth, semantics, spec_meter);
        if let Some(sem_s) = semantics
            && spec.image_layers > 1
            && meter.auto_balance != legacy.auto_balance
        {
            meter.auto_balance = self.guard_skin_balance(legacy, meter, &colour, &sem_s.face);
        }
        Some(meter)
    }

    fn guard_skin_balance(&self, base: PrintMeter, candidate: PrintMeter, records: &[[f32; 3]], face: &[f32]) -> [f32; 3] {
        let faces: Vec<_> = records.iter().zip(face).filter_map(|(record, &weight)| (weight > 0.25).then_some(record)).collect();
        if faces.len() < 4 {
            return candidate.auto_balance;
        }
        let lighten = candidate.auto_ev / self.stops_per_log.abs();
        let chroma = |record, balance| {
            let (graded, slide) = self.grade_record(record, candidate.auto_grade, balance, lighten);
            let xyz = self.print.eval_xyz(graded, self.grey.record, slide);
            let [_, a, b] = lab_of_xyz(xyz.map(f64::from));
            [a, b]
        };
        let reference = self.printer_balance(base.auto_balance);
        let count = faces.len().min(16);
        let samples: Vec<_> = (0..count)
            .map(|i| {
                let record = *faces[(2 * i + 1) * faces.len() / (2 * count)];
                (record, chroma(record, reference))
            })
            .collect();

        let mut trial = candidate.auto_balance;
        for _ in 0..5 {
            let balance = self.printer_balance(trial);
            let mut shifts = [0.0; 16];
            for (shift, &(record, [a, b])) in shifts.iter_mut().zip(&samples) {
                let [new_a, new_b] = chroma(record, balance);
                *shift = (new_a - a).hypot(new_b - b);
            }
            shifts[..count].sort_unstable_by(f64::total_cmp);
            if shifts[count / 2] <= 2.0 {
                return trial;
            }
            trial = std::array::from_fn(|c| 0.5 * (base.auto_balance[c] + trial[c]));
        }
        base.auto_balance
    }

    fn printer_balance(&self, auto: [f32; 3]) -> [f32; 3] {
        std::array::from_fn(|c| auto[c] + self.negative.spec.printer_balance[c])
    }

    pub(crate) fn grade_and_balance(&self, meter: PrintMeter) -> (f32, [f32; 3], f32) {
        let r = &self.request;
        let spec = self.negative.spec;
        let filt = r.enlarger_cmy.map(|v| v * 0.01);
        let contrast_mul = (1.0 + 0.004 * self.light.contrast).clamp(0.6, 1.5);
        let mut grade = r.paper_grade * meter.auto_grade * contrast_mul;
        let mut balance = self.printer_balance(meter.auto_balance);
        if spec.kind == FilmKind::Bw {
            grade *= 1.0 + 0.6 * (filt[1] - filt[2]);
        } else {
            for c in 0..3 {
                balance[c] -= filt[c];
            }
        }
        let wb_ev = 0.003 * self.light.whites + 0.003 * self.light.blacks;
        let lighten = LOG10_2 * (r.enlarger_ev + wb_ev) + meter.auto_ev / self.stops_per_log.abs();
        (grade, balance, lighten)
    }

    fn grade_record(&self, ag: [f32; 3], grade: f32, balance: [f32; 3], lighten: f32) -> ([f32; 3], [f32; 3]) {
        let graded = [
            (ag[0] + balance[0] - lighten) * grade,
            (ag[1] + balance[1] - lighten) * grade,
            (ag[2] + balance[2] - lighten) * grade,
        ];
        let slide_about_card = if self.negative.spec.kind == FilmKind::Reversal && self.request.output_mode.scanner().is_some() {
            let lut = self.read_lut.as_deref().unwrap();
            let cal = self.scan_cal.as_ref().unwrap();
            let sd = [
                (graded[0] + self.grey.record[0]).clamp(0.0, SLIDE_DENSITY_MAX as f32 - 1e-3) + self.print.d_min,
                (graded[1] + self.grey.record[1]).clamp(0.0, SLIDE_DENSITY_MAX as f32 - 1e-3) + self.print.d_min,
                (graded[2] + self.grey.record[2]).clamp(0.0, SLIDE_DENSITY_MAX as f32 - 1e-3) + self.print.d_min,
            ];
            let light = lookup_density_lut(lut, SLIDE_DENSITY_MAX as f32, sd);
            let rec = cal.record(light);
            [rec[0] - self.slide_card_rec[0], rec[1] - self.slide_card_rec[1], rec[2] - self.slide_card_rec[2]]
        } else {
            [0.0; 3]
        };
        (graded, slide_about_card)
    }

    pub fn finish(&self, textured: &Textured, meter: PrintMeter) -> Option<Toned> {
        let len = textured.region.w * textured.region.h;
        let mut rgb = vec![[0.0f32; 3]; len];
        self.finish_into(textured, meter, &mut rgb).then_some(Toned { region: textured.region, rgb, masks: None, part: false })
    }

    pub fn finish_srgb8_into(&self, textured: &Textured, meter: PrintMeter, out: &mut [[u8; 4]]) -> bool {
        let len = textured.region.w * textured.region.h;
        if out.len() != len {
            return false;
        }
        if textured.gpu {
            return crate::gpu::darkroom_finish_srgb8_into(self, textured, meter, out);
        }
        self.finish_cpu(textured, meter, out, lightcraft_engine::pipeline::finish::srgb8_encoder());
        true
    }

    pub fn finish_srgb8_present(&self, textured: &Textured, meter: PrintMeter) -> Option<(u64, Vec<u32>)> {
        if !textured.gpu {
            return None;
        }
        crate::gpu::darkroom_finish_srgb8_present(self, textured, meter)
    }

    pub fn finish_into(&self, textured: &Textured, meter: PrintMeter, out: &mut [[f32; 3]]) -> bool {
        let len = textured.region.w * textured.region.h;
        if out.len() != len {
            return false;
        }
        if textured.gpu {
            return crate::gpu::darkroom_finish_into(self, textured, meter, out);
        }
        self.finish_cpu(textured, meter, out, std::convert::identity);
        true
    }

    fn finish_cpu<T: Send>(&self, textured: &Textured, meter: PrintMeter, out: &mut [T], encode: impl Fn([f32; 3]) -> T + Sync) {
        let (grade, balance, lighten) = self.grade_and_balance(meter);
        let print = |density, grade, lighten| {
            let (graded, slide_about_card) = self.grade_record(self.about_grey(density), grade, balance, lighten);
            encode(self.print.eval_linear_rec2020(graded, self.grey.record, slide_about_card))
        };
        if let Some(df) = self.depth.as_ref().filter(|_| self.request.depth_sculpt > 0.0) {
            let r = textured.region;
            let frame = textured.frame;
            let inv_w = 1.0 / (frame.w.saturating_sub(1).max(1) as f32);
            let inv_h = 1.0 / (frame.h.saturating_sub(1).max(1) as f32);
            let inv_stops = 1.0 / self.stops_per_log.abs();
            let strength = self.request.depth_sculpt;
            out.par_chunks_mut(r.w.max(1)).enumerate().for_each(|(j, row)| {
                let v = (r.y + j) as f32 * inv_h;
                let src_row = &textured.rgb[j * r.w..][..r.w];
                for (i, dst) in row.iter_mut().enumerate() {
                    let u = (r.x + i) as f32 * inv_w;
                    let pm = df.sample_print(u, v);
                    let lighten_px = lighten + (strength * pm[0]) * inv_stops;
                    let grade_px = grade * (1.0 + strength * pm[1]);
                    *dst = print(src_row[i], grade_px, lighten_px);
                }
            });
            return;
        }
        out.par_iter_mut().zip(&textured.rgb).for_each(|(dst, &density)| *dst = print(density, grade, lighten));
    }

    pub fn point_xyz_to_outputs(&self, xyz: [f32; 3], meter: PrintMeter) -> ([f32; 3], [f32; 3], [f32; 3]) {
        let density = self.negative.develop_point_xyz(xyz);
        let (grade, balance, lighten) = self.grade_and_balance(meter);
        let (graded, slide_about_card) = self.grade_record(self.about_grey(density), grade, balance, lighten);
        let out_xyz = self.print.eval_xyz(graded, self.grey.record, slide_about_card);
        let out_srgb = self.print.eval_linear_srgb(graded, self.grey.record, slide_about_card);
        let out_rec2020 = self.print.eval_linear_rec2020(graded, self.grey.record, slide_about_card);
        (out_xyz, out_srgb, out_rec2020)
    }
}
