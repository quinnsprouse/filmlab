use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stock {
    #[default]
    Portra400,
    Gold200,
    Fuji400H,
    CineStill800T,
    Ektachrome100,
    TriX400,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Paper {
    #[default]
    Auto,
    Endura,
    Premier,
    Crystal,
    Fiber,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutputMode {
    #[default]
    Ra4,
    Noritsu,
    Frontier,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Format {
    #[default]
    Mm35,
    Mm6x7,
    Mm4x5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilmKind {
    Negative,
    Reversal,
    Bw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConcretePaper {
    Endura,
    Premier,
    Crystal,
    Fiber,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScannerId {
    Noritsu,
    Frontier,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PhysicalRequest {
    pub stock: Stock,
    pub paper: Paper,
    pub output_mode: OutputMode,
    pub format: Format,
    pub film_ev: f32,
    pub push_stops: f32,
    pub auto_print: bool,
    pub enlarger_ev: f32,
    pub paper_grade: f32,
    pub enlarger_cmy: [f32; 3],
    pub depth_sculpt: f32,
    pub halation: f32,
    pub grain: f32,
    pub lens_character: f32,
    pub tungsten_filter: bool,
    pub print_to_grey_card: bool,
}

impl Default for PhysicalRequest {
    fn default() -> Self {
        PhysicalRequest {
            stock: Stock::Portra400,
            paper: Paper::Auto,
            output_mode: OutputMode::Ra4,
            format: Format::Mm35,
            film_ev: 0.0,
            push_stops: 0.0,
            auto_print: true,
            enlarger_ev: 0.0,
            paper_grade: 1.0,
            enlarger_cmy: [0.0; 3],
            depth_sculpt: 1.0,
            halation: 1.0,
            grain: 1.0,
            lens_character: 1.0,
            tungsten_filter: false,
            print_to_grey_card: true,
        }
    }
}

impl Format {
    pub fn short_edge_mm(self) -> f32 {
        match self {
            Format::Mm35 => 24.0,
            Format::Mm6x7 => 56.0,
            Format::Mm4x5 => 100.0,
        }
    }
}

impl Stock {
    pub const ALL: [Self; 6] = [Self::Portra400, Self::Gold200, Self::Fuji400H, Self::CineStill800T, Self::Ektachrome100, Self::TriX400];

    pub fn preset(self) -> PhysicalRequest {
        let base = PhysicalRequest { stock: self, ..PhysicalRequest::default() };
        match self {
            Stock::Portra400 => PhysicalRequest {
                paper: Paper::Endura,
                output_mode: OutputMode::Ra4,
                film_ev: 0.8,
                enlarger_ev: 0.10,
                paper_grade: 1.05,
                enlarger_cmy: [1.0, 0.0, -1.0],
                halation: 1.15,
                grain: 0.85,
                lens_character: 1.05,
                ..base
            },
            Stock::Gold200 => PhysicalRequest {
                paper: Paper::Endura,
                output_mode: OutputMode::Ra4,
                film_ev: 0.8,
                enlarger_ev: 0.12,
                paper_grade: 1.06,
                enlarger_cmy: [1.0, 0.0, -1.0],
                halation: 1.2,
                grain: 0.85,
                lens_character: 1.05,
                ..base
            },
            Stock::Fuji400H => PhysicalRequest {
                paper: Paper::Crystal,
                output_mode: OutputMode::Ra4,
                film_ev: 0.9,
                enlarger_ev: 0.12,
                paper_grade: 1.06,
                enlarger_cmy: [0.5, 0.0, -0.5],
                halation: 1.1,
                grain: 0.85,
                lens_character: 1.05,
                ..base
            },
            Stock::CineStill800T => PhysicalRequest {
                paper: Paper::Auto,
                output_mode: OutputMode::Noritsu,
                film_ev: 0.6,
                enlarger_ev: 0.08,
                paper_grade: 1.05,
                enlarger_cmy: [1.5, -0.5, -1.5],
                halation: 1.5,
                grain: 0.85,
                lens_character: 1.15,
                ..base
            },
            Stock::Ektachrome100 => PhysicalRequest {
                paper: Paper::Auto,
                output_mode: OutputMode::Noritsu,
                film_ev: 0.1,
                enlarger_ev: 0.12,
                paper_grade: 1.04,
                enlarger_cmy: [1.0, 0.0, -1.0],
                halation: 1.15,
                grain: 0.8,
                lens_character: 1.05,
                ..base
            },
            Stock::TriX400 => PhysicalRequest {
                paper: Paper::Fiber,
                output_mode: OutputMode::Ra4,
                film_ev: 0.6,
                enlarger_ev: 0.10,
                halation: 1.15,
                grain: 0.9,
                lens_character: 1.15,
                ..base
            },
        }
    }

    pub fn spec(self) -> &'static FilmSpec {
        match self {
            Stock::Portra400 => &PORTRA_400,
            Stock::Gold200 => &GOLD_200,
            Stock::Fuji400H => &FUJI_400H,
            Stock::CineStill800T => &CINESTILL_800T,
            Stock::Ektachrome100 => &EKTACHROME_100,
            Stock::TriX400 => &TRIX_400,
        }
    }

    pub fn resolve_paper(self, paper: Paper) -> Option<ConcretePaper> {
        let spec = self.spec();
        if spec.kind == FilmKind::Reversal {
            return None;
        }
        match paper {
            Paper::Auto => spec.default_paper,
            Paper::Endura => Some(ConcretePaper::Endura),
            Paper::Premier => Some(ConcretePaper::Premier),
            Paper::Crystal => Some(ConcretePaper::Crystal),
            Paper::Fiber => Some(ConcretePaper::Fiber),
        }
    }

    pub fn index(self) -> usize {
        match self {
            Stock::Portra400 => 0,
            Stock::Gold200 => 1,
            Stock::Fuji400H => 2,
            Stock::CineStill800T => 3,
            Stock::Ektachrome100 => 4,
            Stock::TriX400 => 5,
        }
    }
}

impl ConcretePaper {
    pub fn spec(self) -> &'static PaperSpec {
        match self {
            ConcretePaper::Endura => &PAPER_ENDURA,
            ConcretePaper::Premier => &PAPER_PREMIER,
            ConcretePaper::Crystal => &PAPER_CRYSTAL,
            ConcretePaper::Fiber => &PAPER_FIBER,
        }
    }
}

impl OutputMode {
    pub fn scanner(self) -> Option<ScannerId> {
        match self {
            OutputMode::Ra4 => None,
            OutputMode::Noritsu => Some(ScannerId::Noritsu),
            OutputMode::Frontier => Some(ScannerId::Frontier),
        }
    }
}

impl ScannerId {
    pub fn spec(self) -> &'static ScannerSpec {
        match self {
            ScannerId::Noritsu => &SCANNER_NORITSU,
            ScannerId::Frontier => &SCANNER_FRONTIER,
        }
    }
}

pub struct LayerSensitivity {
    pub band: (f64, f64, f64, f64),
    pub lobes: &'static [(f64, f64, f64)],
    pub leaks: &'static [(f64, f64, f64)],
}

pub struct FilmSpec {
    pub kind: FilmKind,
    pub default_paper: Option<ConcretePaper>,
    pub balance_kelvin: Option<f64>,
    pub cast_keep: f64,
    pub cast_lean: [f64; 3],
    pub image_layers: usize,
    pub sensing_layers: usize,
    pub sensitivity: &'static [LayerSensitivity],
    pub dye_shift: f64,
    pub mask_strength: f64,
    pub gamma: [f64; 3],
    pub toe_x: [f64; 3],
    pub toe_w: [f64; 3],
    pub shoulder_w: [f64; 3],
    pub d_range: [f64; 3],
    pub mid_density: f64,
    pub d_min: f64,
    pub fog: f64,
    pub push_gamma: [f64; 3],
    pub push_speed: f64,
    pub interimage: [[f64; 4]; 3],
    pub interimage_release: [f64; 3],
    pub interimage_density_power: f64,
    pub edge: f64,
    pub interimage_core_um: f64,
    pub interimage_tail_um: f64,
    pub interimage_tail_w: f64,
    pub mtf_core_um: [f64; 3],
    pub mtf_tail_um: [f64; 3],
    pub mtf_tail_w: f64,
    pub halation: [f32; 3],
    pub halation_core_um: f64,
    pub halation_ring_um: f64,
    pub grain_sigma: f32,
    pub grain_size: f32,
    pub grain_layers: [f32; 3],
    pub grain_colour_share: f32,
    pub grain_toe_floor: f32,
    pub printer_balance: [f32; 3],
    pub balance_keep: f64,
    pub callier: f64,
    pub projection_flare: f32,
    pub scan_gain: f32,
}

#[derive(Clone, Copy)]
pub struct ToneCurveSpec {
    pub channels: usize,
    pub gamma: [f64; 3],
    pub d_max: [f64; 3],
    pub toe_w: [f64; 3],
    pub shoulder_w: [f64; 3],
    pub fog: f64,
    pub mid_density: f64,
}

pub struct PaperSpec {
    pub is_ra4: bool,
    pub tone: ToneCurveSpec,
    pub glare: f64,
    pub white: f64,
    pub base_reflectance: f64,
    pub white_ab: [f64; 2],
    pub image_warmth: f64,
}

pub enum ScannerSource {
    Led([(f64, f64); 3]),
    Halogen { kelvin: f64, bands: [(f64, f64, f64); 3] },
}

pub struct ScannerSpec {
    pub source: ScannerSource,
    pub printing_match: f64,
    pub dye_set: ConcretePaper,
    pub dye_mix: f32,
    pub colour: [[f64; 3]; 3],
    pub white: f32,
    pub black_flare: f32,
    pub callier: f64,
    pub tone_negative: ToneCurveSpec,
    pub tone_bw: ToneCurveSpec,
    pub tone_reversal: ToneCurveSpec,
}

impl ScannerSpec {
    pub fn tone_for(&self, kind: FilmKind) -> ToneCurveSpec {
        match kind {
            FilmKind::Negative => self.tone_negative,
            FilmKind::Bw => self.tone_bw,
            FilmKind::Reversal => self.tone_reversal,
        }
    }
}

static PORTRA_SENS: [LayerSensitivity; 3] = [
    LayerSensitivity { band: (575.0, 665.0, 11.0, 6.5), lobes: &[(0.55, 646.0, 18.0)], leaks: &[] },
    LayerSensitivity { band: (509.0, 577.0, 12.0, 7.0), lobes: &[(0.50, 550.0, 16.0)], leaks: &[] },
    LayerSensitivity { band: (392.0, 500.9, 8.0, 9.0), lobes: &[(0.30, 468.0, 16.0)], leaks: &[] },
];

static GOLD_SENS: [LayerSensitivity; 3] = [
    LayerSensitivity { band: (567.0, 657.9, 12.0, 7.0), lobes: &[(0.55, 632.0, 20.0)], leaks: &[] },
    LayerSensitivity { band: (507.0, 582.9, 12.0, 7.5), lobes: &[(0.50, 546.0, 17.0)], leaks: &[] },
    LayerSensitivity { band: (400.0, 494.0, 8.0, 8.0), lobes: &[(0.40, 452.0, 15.0)], leaks: &[] },
];

static FUJI_SENS: [LayerSensitivity; 4] = [
    LayerSensitivity { band: (582.6, 664.5, 10.0, 6.5), lobes: &[(0.55, 640.0, 17.0)], leaks: &[] },
    LayerSensitivity { band: (512.2, 588.1, 11.0, 7.0), lobes: &[(0.50, 546.0, 15.0)], leaks: &[(0.004, 450.0, 24.0)] },
    LayerSensitivity { band: (394.0, 494.5, 8.0, 8.5), lobes: &[(0.35, 458.0, 15.0)], leaks: &[] },
    LayerSensitivity { band: (470.0, 540.0, 9.0, 10.0), lobes: &[(0.60, 506.0, 14.0)], leaks: &[] },
];

static CINESTILL_SENS: [LayerSensitivity; 3] = [
    LayerSensitivity { band: (579.0, 677.0, 11.0, 6.5), lobes: &[(0.55, 652.0, 19.0)], leaks: &[] },
    LayerSensitivity { band: (506.6, 579.1, 12.0, 7.0), lobes: &[(0.50, 550.0, 16.0)], leaks: &[(0.001, 450.0, 24.0)] },
    LayerSensitivity { band: (392.0, 497.2, 8.0, 9.0), lobes: &[(0.30, 466.0, 16.0)], leaks: &[] },
];

static EKTACHROME_SENS: [LayerSensitivity; 3] = [
    LayerSensitivity { band: (583.0, 661.0, 9.0, 6.0), lobes: &[(0.60, 642.0, 16.0)], leaks: &[] },
    LayerSensitivity { band: (511.0, 586.7, 10.0, 6.5), lobes: &[(0.55, 548.0, 14.0)], leaks: &[] },
    LayerSensitivity { band: (398.0, 493.0, 8.0, 7.5), lobes: &[(0.45, 446.0, 14.0)], leaks: &[] },
];

static TRIX_SENS: [LayerSensitivity; 1] = [LayerSensitivity {
    band: (388.0, 656.0, 9.0, 8.0),
    lobes: &[(-0.28, 508.0, 24.0), (0.22, 632.0, 22.0), (0.18, 430.0, 26.0)],
    leaks: &[],
}];

pub static PORTRA_400: FilmSpec = FilmSpec {
    kind: FilmKind::Negative,
    default_paper: Some(ConcretePaper::Endura),
    balance_kelvin: None,
    cast_keep: 0.0,
    cast_lean: [0.0; 3],
    image_layers: 3,
    sensing_layers: 3,
    sensitivity: &PORTRA_SENS,
    dye_shift: 0.0,
    mask_strength: 0.92,
    gamma: [0.58, 0.58, 0.58],
    toe_x: [-1.32, -1.32, -1.34],
    toe_w: [0.24, 0.25, 0.205],
    shoulder_w: [0.50, 0.50, 0.50],
    d_range: [2.05, 2.05, 2.05],
    mid_density: 0.0,
    d_min: 0.0,
    fog: 0.02,
    push_gamma: [0.15, 0.13, 0.11],
    push_speed: 0.10,
    interimage: [[0.000, 0.139, -0.114, 0.0], [0.876, 0.000, 0.133, 0.0], [0.330, 0.120, 0.000, 0.0]],
    interimage_release: [-0.274, 0.278, -0.525],
    interimage_density_power: 0.374,
    edge: 0.30,
    interimage_core_um: 16.0,
    interimage_tail_um: 140.0,
    interimage_tail_w: 0.08,
    mtf_core_um: [5.3, 4.1, 3.4],
    mtf_tail_um: [15.5, 12.0, 9.5],
    mtf_tail_w: 0.14,
    halation: [0.018, 0.003, 0.0],
    halation_core_um: 58.0,
    halation_ring_um: 0.0,
    grain_sigma: 0.0265,
    grain_size: 1.0,
    grain_layers: [0.82, 0.98, 1.28],
    grain_colour_share: 0.46,
    grain_toe_floor: 0.14,
    printer_balance: [0.0; 3],
    balance_keep: 0.40,
    callier: 1.0,
    projection_flare: 0.0,
    scan_gain: 0.0,
};

pub static GOLD_200: FilmSpec = FilmSpec {
    kind: FilmKind::Negative,
    default_paper: Some(ConcretePaper::Premier),
    balance_kelvin: None,
    cast_keep: 0.0,
    cast_lean: [0.0; 3],
    image_layers: 3,
    sensing_layers: 3,
    sensitivity: &GOLD_SENS,
    dye_shift: -4.0,
    mask_strength: 0.82,
    gamma: [0.64, 0.64, 0.64],
    toe_x: [-1.24, -1.25, -1.28],
    toe_w: [0.22, 0.225, 0.19],
    shoulder_w: [0.36, 0.36, 0.36],
    d_range: [2.18, 2.18, 2.18],
    mid_density: 0.0,
    d_min: 0.0,
    fog: 0.03,
    push_gamma: [0.16, 0.14, 0.12],
    push_speed: 0.10,
    interimage: [[0.000, 0.375, -0.128, 0.0], [1.118, 0.000, 0.163, 0.0], [0.292, 0.319, 0.000, 0.0]],
    interimage_release: [-0.343, 0.382, -0.531],
    interimage_density_power: 0.230,
    edge: 0.34,
    interimage_core_um: 18.0,
    interimage_tail_um: 150.0,
    interimage_tail_w: 0.09,
    mtf_core_um: [5.8, 4.4, 3.6],
    mtf_tail_um: [17.0, 13.0, 11.0],
    mtf_tail_w: 0.16,
    halation: [0.055, 0.010, 0.001],
    halation_core_um: 62.0,
    halation_ring_um: 0.0,
    grain_sigma: 0.024,
    grain_size: 1.0,
    grain_layers: [0.85, 1.00, 1.32],
    grain_colour_share: 0.37,
    grain_toe_floor: 0.15,
    printer_balance: [0.0; 3],
    balance_keep: 0.55,
    callier: 1.0,
    projection_flare: 0.0,
    scan_gain: 0.0,
};

pub static FUJI_400H: FilmSpec = FilmSpec {
    kind: FilmKind::Negative,
    default_paper: Some(ConcretePaper::Crystal),
    balance_kelvin: None,
    cast_keep: 0.0,
    cast_lean: [0.0; 3],
    image_layers: 3,
    sensing_layers: 4,
    sensitivity: &FUJI_SENS,
    dye_shift: 3.0,
    mask_strength: 0.95,
    gamma: [0.57, 0.57, 0.57],
    toe_x: [-1.30, -1.28, -1.30],
    toe_w: [0.215, 0.24, 0.255],
    shoulder_w: [0.42, 0.42, 0.42],
    d_range: [2.20, 2.20, 2.20],
    mid_density: 0.0,
    d_min: 0.0,
    fog: 0.02,
    push_gamma: [0.15, 0.13, 0.11],
    push_speed: 0.10,
    interimage: [[0.000, -0.325, -0.230, 0.497], [0.717, 0.000, -0.072, 0.060], [0.210, 0.050, 0.000, -0.298]],
    interimage_release: [0.605, 0.456, -0.795],
    interimage_density_power: 0.645,
    edge: 0.30,
    interimage_core_um: 16.0,
    interimage_tail_um: 140.0,
    interimage_tail_w: 0.08,
    mtf_core_um: [5.3, 4.1, 3.2],
    mtf_tail_um: [15.5, 12.0, 9.5],
    mtf_tail_w: 0.14,
    halation: [0.015, 0.002, 0.0],
    halation_core_um: 56.0,
    halation_ring_um: 0.0,
    grain_sigma: 0.019,
    grain_size: 1.0,
    grain_layers: [0.82, 0.96, 1.28],
    grain_colour_share: 0.22,
    grain_toe_floor: 0.14,
    printer_balance: [0.0; 3],
    balance_keep: 0.52,
    callier: 1.0,
    projection_flare: 0.0,
    scan_gain: 0.0,
};

pub static CINESTILL_800T: FilmSpec = FilmSpec {
    kind: FilmKind::Negative,
    default_paper: Some(ConcretePaper::Crystal),
    balance_kelvin: Some(3200.0),
    cast_keep: 0.08,
    cast_lean: [0.01, -0.02, 0.01],
    image_layers: 3,
    sensing_layers: 3,
    sensitivity: &CINESTILL_SENS,
    dye_shift: 2.0,
    mask_strength: 0.90,
    gamma: [0.62, 0.62, 0.62],
    toe_x: [-1.36, -1.36, -1.36],
    toe_w: [0.25, 0.28, 0.36],
    shoulder_w: [0.40, 0.40, 0.40],
    d_range: [2.20, 2.20, 2.20],
    mid_density: 0.0,
    d_min: 0.0,
    fog: 0.04,
    push_gamma: [0.15, 0.13, 0.11],
    push_speed: 0.10,
    interimage: [[0.000, 0.307, -0.224, 0.0], [0.742, 0.000, -0.030, 0.0], [-0.090, 0.816, 0.000, 0.0]],
    interimage_release: [-0.381, 0.574, -0.537],
    interimage_density_power: 2.200,
    edge: 0.30,
    interimage_core_um: 18.0,
    interimage_tail_um: 150.0,
    interimage_tail_w: 0.08,
    mtf_core_um: [6.2, 4.8, 3.8],
    mtf_tail_um: [20.0, 16.0, 12.5],
    mtf_tail_w: 0.20,
    halation: [0.56, 0.105, 0.006],
    halation_core_um: 70.0,
    halation_ring_um: 225.0,
    grain_sigma: 0.042,
    grain_size: 1.0,
    grain_layers: [0.85, 1.02, 1.38],
    grain_colour_share: 0.23,
    grain_toe_floor: 0.20,
    printer_balance: [0.0; 3],
    balance_keep: 0.60,
    callier: 1.0,
    projection_flare: 0.0,
    scan_gain: 0.0,
};

pub static EKTACHROME_100: FilmSpec = FilmSpec {
    kind: FilmKind::Reversal,
    default_paper: None,
    balance_kelvin: None,
    cast_keep: 0.0,
    cast_lean: [0.0; 3],
    image_layers: 3,
    sensing_layers: 3,
    sensitivity: &EKTACHROME_SENS,
    dye_shift: 0.0,
    mask_strength: 0.0,
    gamma: [1.85, 1.85, 1.85],
    toe_x: [0.0; 3],
    toe_w: [0.23, 0.15, 0.29],
    shoulder_w: [0.358, 0.358, 0.354],
    d_range: [3.25, 3.25, 3.25],
    mid_density: 0.80,
    d_min: 0.0,
    fog: 0.0,
    push_gamma: [0.06, 0.06, 0.06],
    push_speed: 0.22,
    interimage: [[0.000, 0.784, -0.222, 0.0], [0.835, 0.000, -0.027, 0.0], [0.376, 0.391, 0.000, 0.0]],
    interimage_release: [-0.233, 0.207, -0.314],
    interimage_density_power: 2.200,
    edge: 0.40,
    interimage_core_um: 12.0,
    interimage_tail_um: 110.0,
    interimage_tail_w: 0.07,
    mtf_core_um: [4.3, 3.4, 2.8],
    mtf_tail_um: [12.0, 9.5, 8.0],
    mtf_tail_w: 0.11,
    halation: [0.008, 0.001, 0.0],
    halation_core_um: 50.0,
    halation_ring_um: 0.0,
    grain_sigma: 0.0465,
    grain_size: 1.0,
    grain_layers: [0.85, 1.00, 1.25],
    grain_colour_share: 0.25,
    grain_toe_floor: 0.05,
    printer_balance: [0.0; 3],
    balance_keep: 0.75,
    callier: 1.0,
    projection_flare: 0.0012,
    scan_gain: 0.13,
};

pub static TRIX_400: FilmSpec = FilmSpec {
    kind: FilmKind::Bw,
    default_paper: Some(ConcretePaper::Fiber),
    balance_kelvin: None,
    cast_keep: 0.0,
    cast_lean: [0.0; 3],
    image_layers: 1,
    sensing_layers: 1,
    sensitivity: &TRIX_SENS,
    dye_shift: 0.0,
    mask_strength: 0.0,
    gamma: [0.62, 0.62, 0.62],
    toe_x: [-1.38, -1.38, -1.38],
    toe_w: [0.26, 0.26, 0.26],
    shoulder_w: [0.48, 0.48, 0.48],
    d_range: [2.35, 2.35, 2.35],
    mid_density: 0.0,
    d_min: 0.0,
    fog: 0.05,
    push_gamma: [0.20, 0.20, 0.20],
    push_speed: 0.14,
    interimage: [[0.0; 4]; 3],
    interimage_release: [0.0; 3],
    interimage_density_power: 0.0,
    edge: 0.85,
    interimage_core_um: 14.0,
    interimage_tail_um: 120.0,
    interimage_tail_w: 0.10,
    mtf_core_um: [4.3, 4.3, 4.3],
    mtf_tail_um: [13.0, 13.0, 13.0],
    mtf_tail_w: 0.15,
    halation: [0.035, 0.0, 0.0],
    halation_core_um: 60.0,
    halation_ring_um: 0.0,
    grain_sigma: 0.0545,
    grain_size: 1.65,
    grain_layers: [1.0, 1.0, 1.0],
    grain_colour_share: 0.0,
    grain_toe_floor: 0.22,
    printer_balance: [0.0; 3],
    balance_keep: 1.0,
    callier: 1.15,
    projection_flare: 0.0,
    scan_gain: 0.0,
};

pub static PAPER_ENDURA: PaperSpec = PaperSpec {
    is_ra4: true,
    tone: ToneCurveSpec {
        channels: 3,
        gamma: [2.92, 2.92, 2.92],
        d_max: [2.42, 2.37, 2.55],
        toe_w: [0.128, 0.130, 0.134],
        shoulder_w: [0.090, 0.102, 0.080],
        fog: 0.008,
        mid_density: 0.72,
    },
    glare: 0.0018,
    white: 0.975,
    base_reflectance: 0.90,
    white_ab: [0.25, 2.1],
    image_warmth: 0.0,
};

pub static PAPER_PREMIER: PaperSpec = PaperSpec {
    is_ra4: true,
    tone: ToneCurveSpec {
        channels: 3,
        gamma: [3.12, 3.12, 3.12],
        d_max: [2.48, 2.52, 2.74],
        toe_w: [0.126, 0.129, 0.132],
        shoulder_w: [0.082, 0.090, 0.078],
        fog: 0.008,
        mid_density: 0.73,
    },
    glare: 0.0016,
    white: 0.975,
    base_reflectance: 0.91,
    white_ab: [0.30, 2.3],
    image_warmth: 0.0,
};

pub static PAPER_CRYSTAL: PaperSpec = PaperSpec {
    is_ra4: true,
    tone: ToneCurveSpec {
        channels: 3,
        gamma: [3.02, 3.02, 3.02],
        d_max: [2.60, 2.47, 2.50],
        toe_w: [0.128, 0.129, 0.128],
        shoulder_w: [0.080, 0.090, 0.092],
        fog: 0.006,
        mid_density: 0.72,
    },
    glare: 0.0015,
    white: 0.98,
    base_reflectance: 0.92,
    white_ab: [0.05, 0.8],
    image_warmth: 0.0,
};

pub static PAPER_FIBER: PaperSpec = PaperSpec {
    is_ra4: false,
    tone: ToneCurveSpec {
        channels: 1,
        gamma: [2.85, 2.85, 2.85],
        d_max: [2.38, 2.38, 2.38],
        toe_w: [0.105, 0.105, 0.105],
        shoulder_w: [0.14, 0.14, 0.14],
        fog: 0.008,
        mid_density: 0.74,
    },
    glare: 0.0015,
    white: 0.975,
    base_reflectance: 0.90,
    white_ab: [0.25, 1.7],
    image_warmth: 0.026,
};

pub static SCANNER_NORITSU: ScannerSpec = ScannerSpec {
    source: ScannerSource::Led([(635.0, 8.0), (535.0, 14.0), (455.0, 9.5)]),
    printing_match: 0.88,
    dye_set: ConcretePaper::Endura,
    dye_mix: 0.60,
    colour: [[-0.03, 0.03, 0.00], [0.00, -0.09, 0.09], [0.00, 0.00, 0.00]],
    white: 0.985,
    black_flare: 0.0014,
    callier: 1.0,
    tone_negative: ToneCurveSpec {
        channels: 3,
        gamma: [2.92, 2.92, 2.92],
        d_max: [2.68, 2.68, 2.68],
        toe_w: [0.140, 0.144, 0.150],
        shoulder_w: [0.135, 0.135, 0.135],
        fog: 0.009,
        mid_density: 0.71,
    },
    tone_bw: ToneCurveSpec {
        channels: 1,
        gamma: [2.85, 2.85, 2.85],
        d_max: [2.55, 2.55, 2.55],
        toe_w: [0.135, 0.135, 0.135],
        shoulder_w: [0.14, 0.14, 0.14],
        fog: 0.009,
        mid_density: 0.72,
    },
    tone_reversal: ToneCurveSpec {
        channels: 3,
        gamma: [0.98, 0.98, 0.98],
        d_max: [2.65, 2.65, 2.65],
        toe_w: [0.100, 0.100, 0.100],
        shoulder_w: [0.24, 0.24, 0.24],
        fog: 0.009,
        mid_density: 0.68,
    },
};

pub static SCANNER_FRONTIER: ScannerSpec = ScannerSpec {
    source: ScannerSource::Halogen {
        kelvin: 3200.0,
        bands: [(628.0, 682.0, 5.0), (520.0, 566.0, 5.0), (432.0, 478.0, 5.0)],
    },
    printing_match: 1.0,
    dye_set: ConcretePaper::Crystal,
    dye_mix: 0.88,
    colour: [[0.02, -0.02, 0.00], [-0.02, 0.02, 0.00], [0.00, 0.00, 0.00]],
    white: 0.985,
    black_flare: 0.0012,
    callier: 1.05,
    tone_negative: ToneCurveSpec {
        channels: 3,
        gamma: [3.08, 3.08, 3.08],
        d_max: [2.52, 2.42, 2.38],
        toe_w: [0.120, 0.126, 0.130],
        shoulder_w: [0.085, 0.098, 0.105],
        fog: 0.008,
        mid_density: 0.73,
    },
    tone_bw: ToneCurveSpec {
        channels: 1,
        gamma: [3.00, 3.00, 3.00],
        d_max: [2.45, 2.45, 2.45],
        toe_w: [0.115, 0.115, 0.115],
        shoulder_w: [0.11, 0.11, 0.11],
        fog: 0.008,
        mid_density: 0.74,
    },
    tone_reversal: ToneCurveSpec {
        channels: 3,
        gamma: [1.04, 1.04, 1.04],
        d_max: [3.00, 2.92, 2.88],
        toe_w: [0.085, 0.088, 0.087],
        shoulder_w: [0.22, 0.22, 0.24],
        fog: 0.008,
        mid_density: 0.69,
    },
};
