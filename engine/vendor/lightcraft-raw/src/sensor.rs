use crate::demosaic::Samples;
use crate::demosaic::ahd::ahd_region;
use crate::{BlackLevel, Cfa, RawData, RawError, RawImage, Rect, Result, Rgb32f, decode, stretched_height};

const BLACK_RUN: usize = 16;

pub(crate) struct SensorRows<'a> {
    data: &'a RawData,
    stride: usize,
    area: Rect,
    black: &'a BlackLevel,
    scale: f32,
    cfa: Cfa,
}

#[inline(always)]
fn normalize(v: f32, black: f32, scale: f32) -> f32 {
    let n = (v - black) * scale;
    if n.is_finite() { n } else { 0.0 }
}

impl<'a> SensorRows<'a> {
    fn of(raw: &'a RawImage) -> SensorRows<'a> {
        let a = raw.active_area;
        let range = raw.white_at(0) - raw.black.mean();
        SensorRows {
            data: &raw.data,
            stride: raw.width,
            area: a,
            black: &raw.black,
            scale: if range > 0.0 { 1.0 / range } else { 1.0 },
            cfa: raw.cfa.as_ref().map(|c| c.shifted(a.x, a.y)).unwrap_or_else(|| Cfa::bayer_static("RGGB")),
        }
    }

    pub(crate) fn single_plane(raw: &'a RawImage) -> Option<SensorRows<'a>> {
        (raw.cpp == 1 && raw.opcodes.list1.is_empty()).then(|| Self::of(raw))
    }

    pub(crate) fn bayer(raw: &'a RawImage) -> Option<SensorRows<'a>> {
        let a = raw.active_area;
        let bayer = raw.cfa.as_ref().is_some_and(Cfa::is_bayer);
        if !bayer || !raw.opcodes.list2.is_empty() || a.width < 4 || a.height < 4 {
            return None;
        }
        Self::single_plane(raw)
    }

    fn periodic_black(&self) -> Option<usize> {
        let b = self.black;
        let period = b.repeat_cols.max(1);
        (b.delta_h.is_empty() && b.delta_v.is_empty() && period <= BLACK_RUN).then(|| period * BLACK_RUN.div_ceil(period))
    }

    pub(crate) fn fill_row(&self, x: usize, y: usize, out: &mut [f32]) {
        let start = (self.area.y + y) * self.stride + self.area.x + x;
        let Some(run) = self.periodic_black() else {
            for (i, o) in out.iter_mut().enumerate() {
                *o = normalize(self.data.get(start + i), self.black.at(x + i, y, 0, 1), self.scale);
            }
            return;
        };
        let mut blacks = [0f32; 2 * BLACK_RUN];
        for (k, b) in blacks[..run].iter_mut().enumerate() {
            *b = self.black.at(x + k, y, 0, 1);
        }
        let blacks = &blacks[..run];
        let end = start + out.len();
        let scale = self.scale;
        match self.data {
            RawData::U16(d) => {
                for (o, s) in out.chunks_mut(run).zip(d[start..end].chunks(run)) {
                    for ((o, &v), &b) in o.iter_mut().zip(s).zip(blacks) {
                        *o = normalize(f32::from(v), b, scale);
                    }
                }
            }
            RawData::F32(d) => {
                for (o, s) in out.chunks_mut(run).zip(d[start..end].chunks(run)) {
                    for ((o, &v), &b) in o.iter_mut().zip(s).zip(blacks) {
                        *o = normalize(v, b, scale);
                    }
                }
            }
        }
    }
}

impl Samples for SensorRows<'_> {
    fn width(&self) -> usize {
        self.area.width
    }
    fn height(&self) -> usize {
        self.area.height
    }
    fn cfa(&self) -> &Cfa {
        &self.cfa
    }
    fn row_into(&self, x: usize, y: usize, out: &mut [f32]) {
        self.fill_row(x, y, out);
    }
    fn sample(&self, x: usize, y: usize) -> f32 {
        let i = (self.area.y + y) * self.stride + self.area.x + x;
        normalize(self.data.get(i), self.black.at(x, y, 0, 1), self.scale)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CfaFrame {
    raw: RawImage,
}

pub fn decode_cfa(bytes: &[u8]) -> Result<CfaFrame> {
    CfaFrame::new(decode(bytes)?).map_err(|raw| RawError::Unsupported(format!("{:?} raw developed as a whole frame", raw.format)))
}

impl CfaFrame {
    pub fn new(raw: RawImage) -> std::result::Result<CfaFrame, Box<RawImage>> {
        let developed = raw.develop_crop(raw.active_area.width, raw.active_area.height);
        let local = raw.validate().is_ok()
            && raw.opcodes.list3.is_empty()
            && SensorRows::bayer(&raw).is_some()
            && stretched_height(developed.height, raw.pixel_aspect) == developed.height;
        if local { Ok(CfaFrame { raw }) } else { Err(Box::new(raw)) }
    }

    pub fn raw(&self) -> &RawImage {
        &self.raw
    }

    pub fn into_raw(self) -> RawImage {
        self.raw
    }

    pub fn developed_size(&self) -> (usize, usize) {
        let c = self.developed_area();
        (c.width, c.height)
    }

    fn developed_area(&self) -> Rect {
        let a = self.raw.active_area;
        self.raw.develop_crop(a.width, a.height)
    }

    pub fn demosaic_region(&self, region: Rect) -> Rgb32f {
        let c = self.developed_area();
        let r = region.clipped(c.width, c.height);
        ahd_region(&SensorRows::of(&self.raw), Rect::new(c.x + r.x, c.y + r.y, r.width, r.height))
    }

    pub fn to_preview(&self, k: usize, clip: f32) -> Result<Option<(Rgb32f, Vec<u8>)>> {
        self.raw.develop_binned_masked(k, clip)
    }
}
