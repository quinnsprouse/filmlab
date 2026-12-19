use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lightcraft_develop::SegMask;
use rayon::prelude::*;

use super::frame::FrameKey;
use super::{ComputeUnits, rgb_to_nchw, sample_rgb};

pub const MODEL_FILE: &str = "face_parsing.mlmodelc";
pub const LABELS_FILE: &str = "face_parsing_labels.json";
pub const SIDE: usize = 512;
const INPUT_NAME: &str = "image";
const OUTPUT_NAME: &str = "logits";
const CROP_PAD: f64 = 1.8;
const CROP_DROP: f64 = 0.12;
const EDGE_GAIN: f32 = 1.5;
const LOGIT_CAP: f32 = 12.0;
const PARSED_CAPACITY: usize = 16;

const BACKGROUND: u8 = 0;
const SKIN: u8 = 1;
const NOSE: u8 = 2;
const LEFT_EYE: u8 = 4;
const RIGHT_EYE: u8 = 5;
const LEFT_BROW: u8 = 6;
const RIGHT_BROW: u8 = 7;
const LEFT_EAR: u8 = 8;
const RIGHT_EAR: u8 = 9;
const INNER_MOUTH: u8 = 10;
const UPPER_LIP: u8 = 11;
const LOWER_LIP: u8 = 12;
const HAIR: u8 = 13;
const NECK: u8 = 17;
const CLOTH: u8 = 18;

const CANONICAL: [&str; 19] = [
    "bg", "skin", "nose", "glasses", "l_eye", "r_eye", "l_brow", "r_brow", "l_ear", "r_ear", "mouth", "u_lip", "l_lip", "hair", "hat", "ear_r",
    "neck_l", "neck", "cloth",
];

const ALIASES: [(&str, &str); 9] = [
    ("background", "bg"),
    ("eye_g", "glasses"),
    ("eyeglasses", "glasses"),
    ("inner_mouth", "mouth"),
    ("earring", "ear_r"),
    ("earrings", "ear_r"),
    ("necklace", "neck_l"),
    ("clothes", "cloth"),
    ("clothing", "cloth"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FacePart {
    FaceSkin,
    Neck,
    Hair,
    Eyebrows,
    Eyes,
    Lips,
    Teeth,
    Ears,
    Clothes,
}

impl FacePart {
    pub fn classes(self) -> &'static [u8] {
        match self {
            FacePart::FaceSkin => &[SKIN, NOSE, LEFT_EAR, RIGHT_EAR],
            FacePart::Neck => &[NECK],
            FacePart::Hair => &[HAIR],
            FacePart::Eyebrows => &[LEFT_BROW, RIGHT_BROW],
            FacePart::Eyes => &[LEFT_EYE, RIGHT_EYE],
            FacePart::Lips => &[UPPER_LIP, LOWER_LIP],
            FacePart::Teeth => &[INNER_MOUTH],
            FacePart::Ears => &[LEFT_EAR, RIGHT_EAR],
            FacePart::Clothes => &[CLOTH],
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedFace {
    pub crop_rect: [f64; 4],
    pub classes: Vec<u8>,
    pub side: usize,
}

fn model_path() -> Option<PathBuf> {
    super::matting_model(MODEL_FILE)
}

pub fn available() -> bool {
    model_path().is_some()
}

pub fn face_crop(w: usize, h: usize, face_box: [f32; 4]) -> [f64; 4] {
    let (wf, hf) = (w.max(1) as f64, h.max(1) as f64);
    let [bx, by, bw, bh] = face_box.map(f64::from);
    let (fw, fh) = (bw * wf, bh * hf);
    let side = CROP_PAD * fw.max(fh);
    let cx = (bx + 0.5 * bw) * wf;
    let cy = (by + 0.5 * bh) * hf + CROP_DROP * fh;
    let span = |center: f64, len: f64| {
        if side >= len {
            (0.0, 1.0)
        } else {
            let lo = (center - 0.5 * side).clamp(0.0, len - side);
            (lo / len, (lo + side) / len)
        }
    };
    let (x0, x1) = span(cx, wf);
    let (y0, y1) = span(cy, hf);
    [x0, y0, x1, y1]
}

pub fn crop_rgb(rgb: &[u8], w: usize, h: usize, parsed: &ParsedFace) -> Vec<u8> {
    sample_rgb(rgb, w, h, parsed.crop_rect, parsed.side)
}

pub fn parse_face(rgb: &[u8], w: usize, h: usize, face_box: [f32; 4]) -> Result<Option<ParsedFace>, String> {
    let Some(path) = model_path() else { return Ok(None) };
    if w == 0 || h == 0 || rgb.len() != w * h * 3 {
        return Err(format!("face parsing needs {w}x{h} RGB, got {} bytes", rgb.len()));
    }
    if face_box[2] <= 0.0 || face_box[3] <= 0.0 {
        return Ok(None);
    }
    let crop_rect = face_crop(w, h, face_box);
    let input = rgb_to_nchw(&sample_rgb(rgb, w, h, crop_rect, SIDE), SIDE, 3);
    let session = super::session(&path, ComputeUnits::All)?;
    let logits = session.predict_f32(INPUT_NAME, &[1, 3, SIDE, SIDE], &input, OUTPUT_NAME)?;
    let plane = SIDE * SIDE;
    if logits.len() < 2 * plane || logits.len() % plane != 0 {
        return Err(format!("face parsing returned {} values, not a multiple of {plane}", logits.len()));
    }
    let remap = load_labels(logits.len() / plane);
    Ok(Some(ParsedFace { crop_rect, classes: classes_from_logits(&logits, plane, &remap), side: SIDE }))
}

type ParsedEntry = (FrameKey, [u32; 4], Arc<ParsedFace>);

static PARSED: Mutex<VecDeque<ParsedEntry>> = Mutex::new(VecDeque::new());

pub fn parse_face_cached(key: FrameKey, rgb: &[u8], w: usize, h: usize, face_box: [f32; 4]) -> Result<Option<Arc<ParsedFace>>, String> {
    let face_id = face_box.map(f32::to_bits);
    if let Some(found) = remembered_face(key, face_id) {
        return Ok(Some(found));
    }
    let Some(parsed) = parse_face(rgb, w, h, face_box)? else { return Ok(None) };
    let parsed = Arc::new(parsed);
    let mut faces = PARSED.lock().unwrap_or_else(|e| e.into_inner());
    faces.retain(|(k, id, _)| (*k, *id) != (key, face_id));
    faces.push_front((key, face_id, Arc::clone(&parsed)));
    faces.truncate(PARSED_CAPACITY);
    Ok(Some(parsed))
}

fn remembered_face(key: FrameKey, face_id: [u32; 4]) -> Option<Arc<ParsedFace>> {
    let mut faces = PARSED.lock().unwrap_or_else(|e| e.into_inner());
    let at = faces.iter().position(|(k, id, _)| (*k, *id) == (key, face_id))?;
    let entry = faces.remove(at)?;
    let found = Arc::clone(&entry.2);
    faces.push_front(entry);
    Some(found)
}

pub fn forget_parsed() {
    PARSED.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn load_labels(count: usize) -> Vec<u8> {
    static LOADED: Mutex<Option<(usize, Vec<u8>)>> = Mutex::new(None);
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_count, remap)) = loaded.as_ref()
        && *cached_count == count
    {
        return remap.clone();
    }
    let remap = read_labels(count);
    *loaded = Some((count, remap.clone()));
    remap
}

fn read_labels(count: usize) -> Vec<u8> {
    let from_file = super::matting_dir()
        .and_then(|d| std::fs::read_to_string(d.join(LABELS_FILE)).ok())
        .and_then(|text| parse_labels(&text, count));
    from_file.unwrap_or_else(|| default_labels(count))
}

fn default_labels(count: usize) -> Vec<u8> {
    (0..count).map(|i| if i < CANONICAL.len() { i as u8 } else { BACKGROUND }).collect()
}

fn canonical_id(name: &str) -> u8 {
    let lower = name.trim().to_ascii_lowercase();
    let name = ALIASES.iter().find(|(alias, _)| *alias == lower).map_or(lower.as_str(), |(_, canon)| canon);
    CANONICAL.iter().position(|c| *c == name).map_or(BACKGROUND, |i| i as u8)
}

fn parse_labels(text: &str, count: usize) -> Option<Vec<u8>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut remap = vec![BACKGROUND; count];
    match value {
        serde_json::Value::Array(names) => {
            for (slot, name) in remap.iter_mut().zip(&names) {
                *slot = canonical_id(name.as_str()?);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, val) in &map {
                let (index, name) = if let Ok(i) = key.trim().parse::<usize>() {
                    (i, val.as_str()?)
                } else {
                    (usize::try_from(val.as_u64()?).ok()?, key.as_str())
                };
                if let Some(slot) = remap.get_mut(index) {
                    *slot = canonical_id(name);
                }
            }
        }
        _ => return None,
    }
    Some(remap)
}

const ARGMAX_SPAN: usize = 16 * 1024;

fn classes_from_logits(logits: &[f32], plane: usize, remap: &[u8]) -> Vec<u8> {
    let channels = logits.len() / plane.max(1);
    let mut classes = vec![BACKGROUND; plane];
    classes.par_chunks_mut(ARGMAX_SPAN).enumerate().for_each(|(span, out)| {
        let start = span * ARGMAX_SPAN;
        let mut best_val = vec![f32::NEG_INFINITY; out.len()];
        let mut best = vec![0usize; out.len()];
        for channel in 0..channels {
            let row = &logits[channel * plane + start..][..out.len()];
            for ((top, idx), &v) in best_val.iter_mut().zip(best.iter_mut()).zip(row) {
                if v > *top {
                    *top = v;
                    *idx = channel;
                }
            }
        }
        for (class, idx) in out.iter_mut().zip(best) {
            *class = remap.get(idx).copied().unwrap_or(BACKGROUND);
        }
    });
    classes
}

fn looks_like_teeth(px: &[u8]) -> bool {
    let [r, g, b] = [px[0], px[1], px[2]].map(|v| f32::from(v) / 255.0);
    let luma = 0.299 * r + 0.587 * g + 0.114 * b;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let saturation = if max > 1e-4 { (max - min) / max } else { 0.0 };
    luma > 0.32 && saturation < 0.38
}

pub fn part_members(parsed: &ParsedFace, part: FacePart, rgb_crop: Option<&[u8]>) -> Vec<bool> {
    parts_members(parsed, &[part], rgb_crop)
}

fn parts_members(parsed: &ParsedFace, parts: &[FacePart], rgb_crop: Option<&[u8]>) -> Vec<bool> {
    let pixels = parsed.side * parsed.side;
    let teeth_rgb = rgb_crop.filter(|c| c.len() == pixels * 3);
    let holds = |part: FacePart, i: usize, class: &u8| {
        part.classes().contains(class) && (part != FacePart::Teeth || teeth_rgb.is_none_or(|rgb| looks_like_teeth(&rgb[i * 3..i * 3 + 3])))
    };
    parsed.classes.iter().take(pixels).enumerate().map(|(i, c)| parts.iter().any(|&part| holds(part, i, c))).collect()
}

pub fn part_to_segmask(parsed: &ParsedFace, part: FacePart, rgb_crop: Option<&[u8]>) -> SegMask {
    SegMask::from_logits_in(parsed.side, &parts_logits(parsed, &[part], rgb_crop), parsed.crop_rect)
}

pub fn parts_logits(parsed: &ParsedFace, parts: &[FacePart], rgb_crop: Option<&[u8]>) -> Vec<f32> {
    signed_distance_logits(&parts_members(parsed, parts, rgb_crop), parsed.side)
}

const FAR: f32 = 1e20;

struct Envelope {
    sites: Vec<usize>,
    bounds: Vec<f32>,
    values: Vec<f32>,
}

impl Envelope {
    fn new(len: usize) -> Envelope {
        Envelope { sites: vec![0; len], bounds: vec![0.0; len + 1], values: vec![0.0; len] }
    }

    fn squared_distance(&mut self, line: &mut [f32]) {
        let n = line.len();
        if n == 0 {
            return;
        }
        let Envelope { sites, bounds, values } = self;
        values[..n].copy_from_slice(line);
        let parabola = |q: usize| values[q] + (q * q) as f32;
        let meet = |q: usize, v: usize| (parabola(q) - parabola(v)) / (2.0 * (q as f32 - v as f32));
        let mut k = 0usize;
        sites[0] = 0;
        bounds[0] = f32::NEG_INFINITY;
        bounds[1] = f32::INFINITY;
        for q in 1..n {
            let mut s = meet(q, sites[k]);
            while s <= bounds[k] {
                k -= 1;
                s = meet(q, sites[k]);
            }
            k += 1;
            sites[k] = q;
            bounds[k] = s;
            bounds[k + 1] = f32::INFINITY;
        }
        k = 0;
        for (q, out) in line.iter_mut().enumerate() {
            while bounds[k + 1] < q as f32 {
                k += 1;
            }
            let gap = q as f32 - sites[k] as f32;
            *out = gap * gap + values[sites[k]];
        }
    }
}

fn transpose(grid: &[f32], side: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; grid.len()];
    out.par_chunks_mut(side).enumerate().for_each(|(x, column)| {
        for (y, v) in column.iter_mut().enumerate() {
            *v = grid[y * side + x];
        }
    });
    out
}

fn squared_distances_along_rows(grid: &mut [f32], side: usize) {
    grid.par_chunks_mut(side).for_each_init(|| Envelope::new(side), |envelope, row| envelope.squared_distance(row));
}

fn distance_to(targets: &[bool], side: usize) -> Vec<f32> {
    if side == 0 {
        return Vec::new();
    }
    let mut grid: Vec<f32> = targets.iter().take(side * side).map(|&t| if t { 0.0 } else { FAR }).collect();
    squared_distances_along_rows(&mut grid, side);
    let mut columns = transpose(&grid, side);
    squared_distances_along_rows(&mut columns, side);
    transpose(&columns, side).into_iter().map(|d| if d >= 0.5 * FAR { f32::INFINITY } else { d.sqrt() }).collect()
}

fn signed_distance_logits(members: &[bool], side: usize) -> Vec<f32> {
    let outside: Vec<bool> = members.iter().map(|m| !m).collect();
    let (to_outside, to_inside) = rayon::join(|| distance_to(&outside, side), || distance_to(members, side));
    members
        .iter()
        .zip(to_outside.iter().zip(&to_inside))
        .map(|(&m, (&out, &inn))| {
            let signed = if m { out - 0.5 } else { 0.5 - inn };
            (signed * EDGE_GAIN).clamp(-LOGIT_CAP, LOGIT_CAP)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GLASSES: u8 = 3;

    fn square_face(side: usize, fill: impl Fn(usize, usize) -> u8) -> ParsedFace {
        let classes = (0..side * side).map(|i| fill(i % side, i / side)).collect();
        ParsedFace { crop_rect: [0.25, 0.25, 0.75, 0.75], classes, side }
    }

    #[test]
    fn crop_is_padded_square_below_face_center() {
        let rect = face_crop(1000, 1000, [0.4, 0.4, 0.2, 0.2]);
        assert!((rect[2] - rect[0] - 0.36).abs() < 1e-6);
        assert!((rect[3] - rect[1] - 0.36).abs() < 1e-6);
        assert!((0.5 * (rect[0] + rect[2]) - 0.5).abs() < 1e-6);
        assert!((0.5 * (rect[1] + rect[3]) - 0.524).abs() < 1e-6);
        assert!(rect[0] <= 0.4 && rect[1] <= 0.4 && rect[2] >= 0.6 && rect[3] >= 0.6);
    }

    #[test]
    fn crop_near_edge_slides_inside_and_stays_square_in_pixels() {
        let (w, h) = (1000usize, 1500usize);
        let rect = face_crop(w, h, [0.0, 0.0, 0.2, 0.2]);
        assert_eq!(rect[0], 0.0);
        assert_eq!(rect[1], 0.0);
        let px_w = (rect[2] - rect[0]) * w as f64;
        let px_h = (rect[3] - rect[1]) * h as f64;
        assert!((px_w - 540.0).abs() < 1e-3 && (px_h - 540.0).abs() < 1e-3);
    }

    #[test]
    fn crop_larger_than_frame_clamps_to_frame() {
        assert_eq!(face_crop(400, 300, [0.1, 0.1, 0.8, 0.8]), [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn face_skin_excludes_features_and_hair() {
        let skin = FacePart::FaceSkin.classes();
        for c in [SKIN, NOSE, LEFT_EAR, RIGHT_EAR] {
            assert!(skin.contains(&c));
        }
        for c in [LEFT_EYE, RIGHT_EYE, LEFT_BROW, RIGHT_BROW, UPPER_LIP, LOWER_LIP, INNER_MOUTH, GLASSES, HAIR, NECK, CLOTH] {
            assert!(!skin.contains(&c), "skin holds class {c}");
        }
        assert_eq!(FacePart::Lips.classes(), &[UPPER_LIP, LOWER_LIP]);
        assert_eq!(FacePart::Teeth.classes(), &[INNER_MOUTH]);
        assert_eq!(FacePart::Neck.classes(), &[NECK]);
    }

    #[test]
    fn part_mask_is_positive_inside_and_negative_outside() {
        let side = 64;
        let parsed = square_face(side, |x, y| {
            if (28..36).contains(&x) && (28..36).contains(&y) {
                LEFT_EYE
            } else if (8..56).contains(&x) && (8..56).contains(&y) {
                SKIN
            } else {
                BACKGROUND
            }
        });
        let seg = part_to_segmask(&parsed, FacePart::FaceSkin, None);
        assert_eq!(seg.rect, Some(parsed.crop_rect));
        let logits = seg.logits().unwrap();
        assert!(logits[16 * side + 16] > 4.0);
        assert!(logits[32 * side + 32] < -4.0);
        assert!(logits[2 * side + 2] < -4.0);
        let edge = logits[8 * side + 30];
        assert!(edge > 0.0 && edge < 2.0, "edge logit {edge}");
    }

    #[test]
    fn empty_part_is_fully_outside() {
        let parsed = square_face(16, |_, _| SKIN);
        let logits = signed_distance_logits(&part_members(&parsed, FacePart::Hair, None), 16);
        assert!(logits.iter().all(|&l| l == -LOGIT_CAP));
    }

    #[test]
    fn teeth_keep_only_bright_neutral_mouth_pixels() {
        let side = 8;
        let parsed = square_face(side, |_, y| if y < 4 { INNER_MOUTH } else { SKIN });
        let mut rgb = vec![0u8; side * side * 3];
        for (i, px) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let x = i % side;
            px.copy_from_slice(if x < 4 { &[235, 228, 215] } else { &[120, 20, 30] });
        }
        let teeth = part_members(&parsed, FacePart::Teeth, Some(&rgb));
        for (i, &t) in teeth.iter().enumerate() {
            let (x, y) = (i % side, i / side);
            assert_eq!(t, y < 4 && x < 4, "pixel {x},{y}");
        }
        let mouth = part_members(&parsed, FacePart::Teeth, None);
        assert_eq!(mouth.iter().filter(|&&m| m).count(), 32);
    }

    #[test]
    fn argmax_remaps_model_classes() {
        let plane = 2;
        let logits = [0.1, 5.0, 3.0, 0.0, -1.0, 1.0];
        let remap = parse_labels(r#"["background", "hair", "Skin"]"#, 3).unwrap();
        assert_eq!(remap, vec![BACKGROUND, HAIR, SKIN]);
        assert_eq!(classes_from_logits(&logits, plane, &remap), vec![HAIR, BACKGROUND]);
    }

    #[test]
    fn argmax_matches_a_per_pixel_scan_across_spans() {
        let plane = ARGMAX_SPAN * 2 + 37;
        let channels = 5;
        let logits: Vec<f32> = (0..plane * channels).map(|i| (i.wrapping_mul(2_654_435_761) % 997) as f32).collect();
        let remap = default_labels(channels);
        let expected: Vec<u8> = (0..plane)
            .map(|p| {
                let mut best = 0;
                for c in 1..channels {
                    if logits[c * plane + p] > logits[best * plane + p] {
                        best = c;
                    }
                }
                remap[best]
            })
            .collect();
        assert_eq!(classes_from_logits(&logits, plane, &remap), expected);
    }

    #[test]
    fn labels_accept_index_objects_and_default_to_celebamask() {
        let remap = parse_labels(r#"{"0": "bg", "2": "neck", "1": "clothes"}"#, 3).unwrap();
        assert_eq!(remap, vec![BACKGROUND, CLOTH, NECK]);
        let by_name = parse_labels(r#"{"background": 0, "neck": 2, "cloth": 1}"#, 3).unwrap();
        assert_eq!(by_name, vec![BACKGROUND, CLOTH, NECK]);
        assert!(parse_labels("not json", 3).is_none());
        let defaults = default_labels(20);
        assert_eq!(defaults[13], HAIR);
        assert_eq!(defaults[19], BACKGROUND);
        assert_eq!(canonical_id("EYE_G"), GLASSES);
    }

    #[test]
    fn distance_transform_is_exactly_euclidean_to_the_nearest_target() {
        let side = 37;
        let targets: Vec<bool> = (0..side * side).map(|i| (i * 7919) % 97 == 0).collect();
        let sites: Vec<(usize, usize)> = (0..side * side).filter(|&i| targets[i]).map(|i| (i % side, i / side)).collect();
        let d = distance_to(&targets, side);
        for (i, &got) in d.iter().enumerate() {
            let (x, y) = (i % side, i / side);
            let want = sites.iter().map(|&(sx, sy)| (x.abs_diff(sx) as f32).hypot(y.abs_diff(sy) as f32)).fold(f32::INFINITY, f32::min);
            assert!((got - want).abs() < 1e-4, "pixel {x},{y}: {got} vs {want}");
        }
        assert!(distance_to(&[false; 16], 4).iter().all(|v| v.is_infinite()));
    }
}
