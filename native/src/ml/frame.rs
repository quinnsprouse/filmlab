use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use filmlab_engine::core::{self, Decoded, DevelopSettings, Engine};
use rayon::prelude::*;
use serde_json::json;

use crate::cache;
use crate::develop::plans::PREVIEW_EDGE;

pub const SIDE: usize = 2048;
pub const DECODE_EDGE: usize = PREVIEW_EDGE as usize;
const CAPACITY: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FrameKey {
    pub photo: u64,
    pub look: u64,
}

impl FrameKey {
    pub fn of(path: &Path, settings: &DevelopSettings) -> FrameKey {
        let look = serde_json::to_vec(settings).map_or(0, |bytes| cache::hash(&[&bytes]));
        FrameKey { photo: photo_id(path), look }
    }

    pub fn of_view(path: &Path, look_hash: u64, w: usize, h: usize) -> FrameKey {
        let look = cache::hash(&[&look_hash.to_le_bytes(), &w.to_le_bytes(), &h.to_le_bytes()]);
        FrameKey { photo: photo_id(path), look }
    }
}

fn photo_id(path: &Path) -> u64 {
    cache::key(path).map_or_else(|| cache::hash(&[path.as_os_str().as_encoded_bytes()]), cache::Key::raw)
}

pub struct MlFrame {
    pub key: FrameKey,
    pub rgb: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

pub struct Crop {
    pub rgb: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub rect: [f64; 4],
}

impl MlFrame {
    pub fn new(key: FrameKey, rgb: Vec<u8>, width: usize, height: usize) -> MlFrame {
        MlFrame { key, rgb, width, height }
    }

    pub fn rgb_within(&self, max_side: usize) -> (Vec<u8>, usize, usize) {
        let (w, h) = fit(self.width, self.height, max_side);
        (area_resample(&self.rgb, self.width, self.height, w, h), w, h)
    }

    pub fn rgba_within(&self, max_side: usize) -> (Vec<u8>, usize, usize) {
        let (rgb, w, h) = self.rgb_within(max_side);
        let mut rgba = vec![255u8; w * h * 4];
        rgba.par_chunks_mut(4).zip(rgb.par_chunks(3)).for_each(|(dst, src)| dst[..3].copy_from_slice(src));
        (rgba, w, h)
    }

    pub fn pixels_across(&self, rect: [f64; 4]) -> f64 {
        ((rect[2] - rect[0]) * self.width as f64).max((rect[3] - rect[1]) * self.height as f64)
    }

    pub fn crop(&self, rect: [f64; 4], max_side: usize) -> Crop {
        let (w, h) = (self.width, self.height);
        let snap = |v: f64, len: usize| ((v.clamp(0.0, 1.0) * len as f64).round() as usize).min(len);
        let (x0, y0) = (snap(rect[0], w).min(w - 1), snap(rect[1], h).min(h - 1));
        let (x1, y1) = (snap(rect[2], w).max(x0 + 1), snap(rect[3], h).max(y0 + 1));
        let (cw, ch) = (x1 - x0, y1 - y0);
        let mut window = Vec::with_capacity(cw * ch * 3);
        for row in self.rgb.chunks_exact(w * 3).skip(y0).take(ch) {
            window.extend_from_slice(&row[x0 * 3..x1 * 3]);
        }
        let (fw, fh) = fit(cw, ch, max_side);
        let actual = [x0 as f64 / w as f64, y0 as f64 / h as f64, x1 as f64 / w as f64, y1 as f64 / h as f64];
        Crop { rgb: area_resample(&window, cw, ch, fw, fh), width: fw, height: fh, rect: actual }
    }
}

fn fit(w: usize, h: usize, max_side: usize) -> (usize, usize) {
    let long = w.max(h).max(1);
    if long <= max_side {
        return (w, h);
    }
    let scale = max_side as f64 / long as f64;
    (((w as f64 * scale).round() as usize).max(1), ((h as f64 * scale).round() as usize).max(1))
}

fn area_resample(rgb: &[u8], w: usize, h: usize, dw: usize, dh: usize) -> Vec<u8> {
    if (dw, dh) == (w, h) {
        return rgb.to_vec();
    }
    let span = |i: usize, src: usize, dst: usize| (i * src / dst, ((i + 1) * src / dst).max(i * src / dst + 1).min(src));
    let columns: Vec<(usize, usize)> = (0..dw).map(|x| span(x, w, dw)).collect();
    let mut out = vec![0u8; dw * dh * 3];
    out.par_chunks_mut(dw * 3).enumerate().for_each(|(y, row)| {
        let (y0, y1) = span(y, h, dh);
        for (px, &(x0, x1)) in row.as_chunks_mut::<3>().0.iter_mut().zip(&columns) {
            let mut sum = [0u32; 3];
            for sy in y0..y1 {
                for src in rgb[(sy * w + x0) * 3..(sy * w + x1) * 3].as_chunks::<3>().0 {
                    for (s, &c) in sum.iter_mut().zip(src) {
                        *s += u32::from(c);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            for (d, s) in px.iter_mut().zip(sum) {
                *d = ((s + n / 2) / n) as u8;
            }
        }
    });
    out
}

static FRAMES: Mutex<VecDeque<Arc<MlFrame>>> = Mutex::new(VecDeque::new());
static RENDERING: Mutex<()> = Mutex::new(());

fn remembered(key: FrameKey) -> Option<Arc<MlFrame>> {
    let mut frames = FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    let at = frames.iter().position(|f| f.key == key)?;
    let found = frames.remove(at)?;
    frames.push_front(Arc::clone(&found));
    Some(found)
}

fn remember(frame: Arc<MlFrame>) {
    let mut frames = FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    frames.retain(|f| f.key != frame.key);
    frames.push_front(frame);
    frames.truncate(CAPACITY);
}

pub fn forget_all() {
    FRAMES.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub fn frame(path: &Path, facts: &str, settings: &DevelopSettings, decoded: Option<Decoded>) -> Result<Arc<MlFrame>, String> {
    let key = FrameKey::of(path, settings);
    if let Some(found) = remembered(key) {
        return Ok(found);
    }
    let _rendering = RENDERING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = remembered(key) {
        return Ok(found);
    }
    let frame = Arc::new(render(key, path, facts, settings, decoded)?);
    remember(Arc::clone(&frame));
    Ok(frame)
}

fn render(key: FrameKey, path: &Path, facts: &str, settings: &DevelopSettings, decoded: Option<Decoded>) -> Result<MlFrame, String> {
    let _zone = crate::profile::zone!("ml frame");
    let source = match decoded {
        Some(d) if d.requested_edge() == DECODE_EDGE => d,
        _ => core::decode_vec(facts, std::fs::read(path).map_err(|e| e.to_string())?, DECODE_EDGE)?,
    };
    let mut engine = Engine::new();
    engine.insert("ml", source);
    let view = json!({"maxW": SIDE, "maxH": SIDE, "applyCrop": false}).to_string();
    let rendered = engine.render_develop("ml", settings, &view)?;
    let (w, h) = (rendered.width as usize, rendered.height as usize);
    let mut rgb = vec![0u8; w * h * 3];
    rgb.par_chunks_mut(3).zip(rendered.rgba.par_chunks(4)).for_each(|(dst, src)| dst.copy_from_slice(&src[..3]));
    Ok(MlFrame::new(key, rgb, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn halves(w: usize, h: usize) -> MlFrame {
        let rgb = (0..w * h).flat_map(|i| if i % w < w / 2 { [200, 0, 0] } else { [0, 0, 200] }).collect();
        MlFrame::new(FrameKey { photo: 1, look: 2 }, rgb, w, h)
    }

    #[test]
    fn crops_and_shrinks_keep_pixels_where_they_were() {
        let frame = halves(400, 200);
        let crop = frame.crop([0.6, 0.1, 0.9, 0.5], 64);
        assert_eq!(crop.rect, [0.6, 0.1, 0.9, 0.5]);
        assert_eq!((crop.width, crop.height), (64, 43));
        assert!(crop.rgb.as_chunks::<3>().0.iter().all(|p| *p == [0, 0, 200]));
        let (small, w, h) = frame.rgb_within(100);
        assert_eq!((w, h), (100, 50));
        assert_eq!(small[..3], [200, 0, 0]);
        assert_eq!(small[(w - 1) * 3..w * 3], [0, 0, 200]);
        let (rgba, ..) = frame.rgba_within(100);
        assert_eq!(rgba[..4], [200, 0, 0, 255]);
        assert_eq!(frame.rgb_within(4000).0, frame.rgb);
    }

    fn raw_photo() -> (std::path::PathBuf, String, DevelopSettings) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/.cache/ricoh-gr3.dng");
        let bytes = std::fs::read(&path).expect("scripts/fixtures.sh downloads the raw photo");
        let probed: serde_json::Value = serde_json::from_str(&core::probe("ricoh-gr3.dng", &bytes).expect("probe")).expect("probe JSON");
        let facts = probed["facts"].to_string();
        let defaults: DevelopSettings = serde_json::from_value(probed["defaults"].clone()).expect("defaults");
        (path, facts, defaults)
    }

    #[test]
    fn analysis_is_identical_when_a_preview_or_full_export_opens_the_raw_first() {
        use crate::develop::plans::Level;

        let (path, facts, defaults) = raw_photo();
        let key = FrameKey::of(&path, &defaults);
        let direct = render(key, &path, &facts, &defaults, None).expect("cold analysis");
        for level in [Level::Preview, Level::Full] {
            let decoded = core::decode_vec(&facts, std::fs::read(&path).unwrap(), level.max_edge()).unwrap();
            let from_source = render(key, &path, &facts, &defaults, Some(decoded)).expect("analysis of a loaded photo");
            assert_eq!((from_source.width, from_source.height), (direct.width, direct.height));
            assert!(from_source.rgb == direct.rgb, "analysis changed after a {level:?} decode");
        }
    }

    #[test]
    fn one_render_serves_every_consumer_of_a_photo_look() {
        let (path, facts, defaults) = raw_photo();
        let first = frame(&path, &facts, &defaults, None).expect("render");
        assert_eq!(first.width.max(first.height), SIDE);
        assert_eq!(first.rgb.len(), first.width * first.height * 3);
        assert!(Arc::ptr_eq(&first, &frame(&path, &facts, &defaults, None).expect("cached")));
        let mut brighter = defaults.clone();
        brighter.light.exposure += 1.0;
        let other = frame(&path, &facts, &brighter, None).expect("render");
        assert_ne!(other.key, first.key);
        assert!(Arc::ptr_eq(&first, &frame(&path, &facts, &defaults, None).expect("still cached")));
    }
}
