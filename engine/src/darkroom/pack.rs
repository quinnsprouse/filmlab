use crate::texture::Size;

use super::{Darkroom, SpatialPlan};
use super::curves::{hypot_table, tanh_table};
use super::develop::callier_of;
use super::meter::PrintMeter;
use super::spectral::{MID_GREY, NEGATIVE_DENSITY_MAX, PRINT_DENSITY_MAX, SLIDE_DENSITY_MAX, WHITE_XY, WHITE_XYZ};
use super::stocks::FilmKind;

pub const HEADER_WORDS: usize = 128;
pub const FINISH_HEADER_WORDS: usize = 152;
pub const SPATIAL_HEADER_WORDS: usize = 192;

fn put_mat3(buf: &mut [f32], at: usize, m: [[f32; 3]; 3]) {
    buf[at..at + 9].copy_from_slice(m.as_flattened());
}

fn append_table(out: &mut Vec<f32>, slot: usize, values: &[f32]) {
    out[slot] = f32::from_bits(out.len() as u32);
    out.extend_from_slice(values);
}

fn development_buffer(dark: &Darkroom, header: usize, extra: usize) -> Vec<f32> {
    let curves = &dark.negative.tables[..dark.negative.spec.image_layers];
    let hypot = &hypot_table().values;
    let curve_words: usize = curves.iter().map(|curve| curve.values.len()).sum();
    let mut out = Vec::with_capacity(header + curve_words + hypot.len() + extra);
    out.resize(header, 0.0);
    fill_common_header(&mut out, dark, PrintMeter::default());
    for (layer, curve) in curves.iter().enumerate() {
        append_table(&mut out, 107 + layer, &curve.values);
    }
    append_table(&mut out, 124, hypot);
    out
}

pub fn pack_develop(dark: &Darkroom) -> Vec<f32> {
    development_buffer(dark, HEADER_WORDS, 0)
}

fn depth_scale(frame: Size) -> [f32; 2] {
    [frame.w, frame.h].map(|n| 1.0 / n.saturating_sub(1).max(1) as f32)
}

pub fn pack_spatial_develop(dark: &Darkroom, plan: &SpatialPlan) -> Vec<f32> {
    let grain_words = plan.grain.as_ref().map_or(0, |g| g.env_table.values.len());
    let mut out = development_buffer(dark, SPATIAL_HEADER_WORDS, grain_words);

    out[128] = plan.optics.cx;
    out[129] = plan.optics.cy;
    out[131] = plan.optics.inv_half_diag_sq;
    out[132..134].copy_from_slice(&depth_scale(plan.optics.frame));
    out[134] = plan.optics.ca_scale;
    out[135] = plan.optics.tan_corner_sq;
    out[136] = plan.optics.glow_skirt;
    if let Some(bf) = &dark.bloom {
        out[137] = f32::from_bits(bf.w as u32);
        out[138] = f32::from_bits(bf.h as u32);
        out[139] = bf.fraction;
        out[176] = 1.0 / plan.optics.frame.w as f32;
        out[177] = 1.0 / plan.optics.frame.h as f32;
    }

    out[140..143].copy_from_slice(&plan.halation.back);
    out[143..146].copy_from_slice(&plan.halation.inv_one_plus_back);
    out[146..150].copy_from_slice(&plan.halation.flood);
    out[150..154].copy_from_slice(&plan.halation.inv_flood);

    out[156] = plan.dir.edge;
    out[157] = plan.dir.core_w;
    out[158] = plan.dir.tail_w;

    if let Some(g) = &plan.grain {
        out[160] = g.w_shared;
        out[161] = g.w_layer;
        out[162..165].copy_from_slice(&g.amp);
        out[165..168].copy_from_slice(&g.inv_d_range);
        append_table(&mut out, 168, &g.env_table.values);
        out[169] = f32::from_bits(u32::from(g.layers.is_some()));
    }
    if let Some(df) = dark.depth.as_ref().filter(|_| dark.request.depth_sculpt > 0.0) {
        out[170] = f32::from_bits(df.w as u32);
        out[171] = f32::from_bits(df.h as u32);
        out[172] = dark.request.depth_sculpt;
        out[173..176].copy_from_slice(&df.air_rgb);
    }

    out
}

fn scan_buffer(dark: &Darkroom, meter: PrintMeter, header: usize, extra: usize) -> Vec<f32> {
    let scan_words = dark.scan_cal.as_ref().map_or(0, |c| c.even_tables.iter().map(|t| t.values.len()).sum());
    let mut out = Vec::with_capacity(header + scan_words + extra);
    out.resize(header, 0.0);
    fill_common_header(&mut out, dark, meter);
    if let Some(cal) = &dark.scan_cal {
        for (k, curve) in cal.even_tables.iter().enumerate() {
            append_table(&mut out, 113 + k, &curve.values);
            out[116 + k] = curve.min;
            out[119 + k] = curve.inv_step;
        }
    }
    out
}

pub fn pack_samples(dark: &Darkroom) -> Vec<f32> {
    if dark.negative.spec.kind == FilmKind::Negative {
        return scan_buffer(dark, PrintMeter::default(), HEADER_WORDS, 0);
    }
    let mut out = vec![0.0; HEADER_WORDS];
    fill_common_header(&mut out, dark, PrintMeter::default());
    out
}

fn finish_buffer(dark: &Darkroom, meter: PrintMeter, frame: Size, extra: usize) -> Vec<f32> {
    let tanh = &tanh_table().values;
    let silver = dark.print.silver_table.as_ref().map(|s| s.xyz_log_f32.as_flattened());
    let projected = dark.print.kind == FilmKind::Reversal && dark.print.mode.scanner().is_none();
    let channels = if projected { 0 } else { dark.negative.spec.image_layers };
    let curves = &dark.print.tone_tables[..channels];
    let tone_words: usize = curves.iter().map(|t| t.values.len()).sum();
    let words = tone_words + silver.map_or(0, <[f32]>::len) + tanh.len() + extra;
    let mut out = scan_buffer(dark, meter, FINISH_HEADER_WORDS, words);
    if let Some(df) = dark.depth.as_ref().filter(|_| dark.request.depth_sculpt > 0.0) {
        out[128] = f32::from_bits(df.w as u32);
        out[129] = f32::from_bits(df.h as u32);
        out[130] = dark.request.depth_sculpt;
        out[131] = 1.0 / dark.stops_per_log.abs();
        out[132..134].copy_from_slice(&depth_scale(frame));
    }
    for (layer, curve) in curves.iter().enumerate() {
        append_table(&mut out, 110 + layer, &curve.values);
    }
    if let Some(values) = silver {
        append_table(&mut out, 122, values);
    }
    append_table(&mut out, 123, tanh);
    out
}

pub fn pack_finish(dark: &Darkroom, meter: PrintMeter, frame: Size) -> Vec<f32> {
    finish_buffer(dark, meter, frame, 0)
}

pub fn pack_finish_srgb8(dark: &Darkroom, meter: PrintMeter, frame: Size, to_out: [[f32; 3]; 3], out_luma: [f32; 3], srgb_lut: &[f32]) -> Vec<f32> {
    let mut out = finish_buffer(dark, meter, frame, srgb_lut.len());
    put_mat3(&mut out, 136, to_out);
    out[145..148].copy_from_slice(&out_luma);
    append_table(&mut out, 148, srgb_lut);
    out
}

fn fill_common_header(out: &mut [f32], dark: &Darkroom, meter: PrintMeter) {
    put_mat3(out, 0, dark.to_xyz);
    put_mat3(out, 9, dark.print.xyz_to_srgb);
    put_mat3(out, 18, dark.print.xyz_to_rec2020);
    put_mat3(out, 27, dark.print.srgb_to_rec2020);
    if let Some(cal) = &dark.scan_cal {
        put_mat3(out, 36, cal.matrix);
    }
    out[45] = dark.negative.ev_gain;
    out[46] = dark.negative.fog;
    out[47] = dark.print.d_min;
    out[48] = dark.print.scan_gain;
    out[49] = dark.print.projection_flare;
    out[50] = dark.print.white;
    out[51] = dark.print.glare;
    out[52] = dark.print.dye_mix;
    out[53..56].copy_from_slice(&dark.print.paper_tint);
    let (grade, balance, lighten) = dark.grade_and_balance(meter);
    out[56] = grade;
    out[57..60].copy_from_slice(&balance);
    out[60] = lighten;
    out[61..64].copy_from_slice(&dark.grey.record);
    out[64..67].copy_from_slice(&dark.slide_card_rec);
    out[67..71].copy_from_slice(&dark.negative.mismatch);
    out[71..83].copy_from_slice(dark.negative.coupling.as_flattened());
    out[83..86].copy_from_slice(&dark.negative.release);
    out[86] = dark.negative.power;
    out[87..90].copy_from_slice(&dark.negative.at_grey);
    out[90..93].copy_from_slice(&dark.negative.inv_gamma);
    out[93..96].copy_from_slice(&dark.negative.d_range);
    out[96] = callier_of(dark.negative.spec, dark.request.output_mode);
    out[97] = 1.0 / NEGATIVE_DENSITY_MAX as f32;
    out[98] = 1.0 / PRINT_DENSITY_MAX as f32;
    out[99] = 1.0 / SLIDE_DENSITY_MAX as f32;
    out[100] = WHITE_XYZ[0] as f32;
    out[101] = WHITE_XYZ[1] as f32;
    out[102] = WHITE_XYZ[2] as f32;
    out[103] = WHITE_XY[0] as f32;
    out[104] = WHITE_XY[1] as f32;
    out[105] = 1.0 / MID_GREY as f32;

    let kind_bits: u32 = match dark.negative.spec.kind {
        FilmKind::Negative => 0,
        FilmKind::Reversal => 1,
        FilmKind::Bw => 2,
    };
    let is_scanner: u32 = if dark.request.output_mode.scanner().is_some() { 4 } else { 0 };
    let has_view: u32 = if dark.print.view_lut.is_some() { 8 } else { 0 };
    let sens_bits: u32 = (dark.negative.spec.sensing_layers as u32 & 15) << 4;
    let img_bits: u32 = (dark.negative.spec.image_layers as u32 & 15) << 8;
    out[106] = f32::from_bits(kind_bits | is_scanner | has_view | sens_bits | img_bits);
}
