use std::sync::OnceLock;

use rayon::prelude::*;

use super::spectral::{WHITE_XY, colorimetry, mul3_f32};
use super::stocks::Stock;

const GRID_BYTES: &[u8] = include_bytes!("exposure_grid.bin");
pub const NX: usize = 113;
pub const NY: usize = 127;
const INV_STEP: [f32; 2] = [f32::from_bits(0x4316_4a80), f32::from_bits(0x4314_ecfa)];

struct TableLayout {
    layers: usize,
    offset: usize,
    bytes: usize,
}

const LAYOUTS: [TableLayout; 7] = [
    TableLayout { layers: 3, offset: 388, bytes: 172_212 },
    TableLayout { layers: 3, offset: 172_600, bytes: 172_212 },
    TableLayout { layers: 4, offset: 344_812, bytes: 229_616 },
    TableLayout { layers: 3, offset: 574_428, bytes: 172_212 },
    TableLayout { layers: 3, offset: 746_640, bytes: 172_212 },
    TableLayout { layers: 1, offset: 918_852, bytes: 57_404 },
    TableLayout { layers: 3, offset: 976_256, bytes: 172_212 },
];

pub struct ExposureTable {
    pub layers: usize,
    pub data: Vec<f32>,
}

pub fn table_index(stock: Stock, tungsten: bool) -> usize {
    if stock == Stock::CineStill800T && tungsten { Stock::ALL.len() } else { stock.index() }
}

pub fn table_for(stock: Stock, tungsten: bool) -> &'static ExposureTable {
    static TABLES: [OnceLock<ExposureTable>; LAYOUTS.len()] = [const { OnceLock::new() }; LAYOUTS.len()];
    let index = table_index(stock, tungsten);
    TABLES[index].get_or_init(|| {
        let layout = &LAYOUTS[index];
        let bytes = &GRID_BYTES[layout.offset..layout.offset + layout.bytes];
        let data = bytes.as_chunks::<4>().0.iter().map(|&b| f32::from_le_bytes(b)).collect();
        ExposureTable { layers: layout.layers, data }
    })
}

pub fn layer_exposure_xyz(xyz: [f32; 3], table: &ExposureTable) -> [f32; 4] {
    let total = xyz[0] + xyz[1] + xyz[2];
    let (x, y, scale) = if total > 1e-9 {
        (xyz[0] / total, xyz[1] / total, total)
    } else {
        (WHITE_XY[0] as f32, WHITE_XY[1] as f32, 0.0)
    };
    let fx = (x * INV_STEP[0]).clamp(0.0, (NX - 1) as f32);
    let fy = (y * INV_STEP[1]).clamp(0.0, (NY - 1) as f32);
    let ix = (fx.floor() as usize).min(NX - 2);
    let iy = (fy.floor() as usize).min(NY - 2);
    let tx = fx - ix as f32;
    let ty = fy - iy as f32;
    let l = table.layers;
    let stride_x = NY * l;
    let p00 = ix * stride_x + iy * l;
    let p01 = p00 + l;
    let p10 = p00 + stride_x;
    let p11 = p10 + l;
    let mut out = [0.0f32; 4];
    for (k, slot) in out.iter_mut().enumerate().take(l) {
        let low = table.data[p00 + k] * (1.0 - ty) + table.data[p01 + k] * ty;
        let high = table.data[p10 + k] * (1.0 - ty) + table.data[p11 + k] * ty;
        *slot = (low * (1.0 - tx) + high * tx) * scale;
    }
    out
}

pub fn rec2020_to_xyz_f32() -> [[f32; 3]; 3] {
    colorimetry().rec2020_to_xyz.map(|r| r.map(|v| v as f32))
}

pub fn layer_exposure_rec2020(rec2020: [f32; 3], to_xyz: [[f32; 3]; 3], table: &ExposureTable) -> [f32; 4] {
    let xyz = mul3_f32(to_xyz, rec2020);
    layer_exposure_xyz(xyz, table)
}

pub(super) fn expose_planes(scene: &[[f32; 3]], to_xyz: [[f32; 3]; 3], table: &ExposureTable, gain: f32) -> Vec<Vec<f32>> {
    let expose = |px| layer_exposure_rec2020(px, to_xyz, table).map(|v| (v * gain).max(1e-7));
    let mut planes: Vec<_> = (0..table.layers).map(|_| vec![0.0; scene.len()]).collect();
    match planes.as_mut_slice() {
        [silver] => (scene, silver).into_par_iter().for_each(|(&px, value)| *value = expose(px)[0]),
        [red, green, blue] => (scene, red, green, blue).into_par_iter().for_each(|(&px, r, g, b)| {
            [*r, *g, *b, _] = expose(px);
        }),
        [red, green, blue, cyan] => (scene, red, green, blue, cyan).into_par_iter().for_each(|(&px, r, g, b, c)| {
            [*r, *g, *b, *c] = expose(px);
        }),
        _ => unreachable!(),
    }
    planes
}
