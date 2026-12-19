use std::sync::Arc;

use lightcraft_color::spline::Lut1;
use lightcraft_develop::DevelopSettings;
use lightcraft_raster::{Plane, Rgb32f};

use crate::finish::FinishParams;
use crate::output::{OutputDepth, OutputSpace};
use crate::tone::{CHROMA_N, GREY, LUT_MIN_EV};
use crate::{Overlay, RenderRequest, SourceInfo, StageCache, film_hook, plan, prepared, settings_for, stop};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneParams {
    pub gain: f32,
    pub ev: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub clarity: f32,
    pub texture: f32,
    pub dehaze: f32,
    pub sharpen: f32,
    pub sharpen_mask: f32,
    pub air: f32,
    pub air_pre: f32,
}

#[derive(Clone, Debug)]
pub struct DisplayParams {
    pub tone: Vec<f32>,
    pub chroma: [f32; CHROMA_N],
    pub floor: f32,
    pub curves: Option<[Lut1; 3]>,
}

pub struct ScenePlanes {
    pub img: Arc<Rgb32f>,
    pub log_l: Option<Arc<Plane>>,
    pub base: Option<Arc<Plane>>,
    pub clarity: Option<Arc<Plane>>,
    pub texture: Option<Arc<Plane>>,
    pub dark: Option<Arc<Plane>>,
    pub scene: SceneParams,
    pub display: Option<DisplayParams>,
    pub width: usize,
    pub height: usize,
    pub origin: [usize; 2],
    pub frame: [usize; 2],
}

fn display_params(fp: &FinishParams, edit: &DevelopSettings, req: &RenderRequest) -> Option<DisplayParams> {
    let plain_request = req.overlay == Overlay::None && req.space == OutputSpace::Srgb && req.depth == OutputDepth::U8 && req.display.is_none() && req.proof.is_none();
    let plain_finish = fp.lut.is_none()
        && fp.ops.is_identity()
        && fp.vig.is_none()
        && fp.grain.is_none()
        && fp.peak == 1.0
        && !edit.hdr.enabled
        && (fp.curves.is_none() || fp.refine_sat >= 1.0);
    let chroma: [f32; CHROMA_N] = fp.tone.chroma_lut().try_into().ok()?;
    (plain_request && plain_finish).then(|| DisplayParams { tone: fp.tone.lut().to_vec(), chroma, floor: GREY * 2f32.powf(LUT_MIN_EV), curves: fp.curves.clone() })
}

pub fn scene_planes(src: &Arc<Rgb32f>, info: &SourceInfo, s: &DevelopSettings, req: &RenderRequest, cache: Option<&StageCache>) -> Option<ScenePlanes> {
    if film_hook::current().is_some() || stop::stopped() {
        return None;
    }
    let effective = s.effective();
    let rendition = settings_for(&effective, req);
    let plan = plan(src, info, &rendition, req);
    if plan.keep.is_some() {
        return None;
    }
    let shared = cache.map(|c| (src, c));
    let prep = prepared(src, shared, info, req, &plan, &mut None)?;
    if !prep.masks.is_empty() || stop::stopped() {
        return None;
    }
    let settings = &*plan.settings;
    let fp = FinishParams::new(settings, &plan.frame, info, prep.img.width, prep.img.height, prep.px_per_long, prep.air, req.space);
    if fp.calib.is_some() || fp.shadow_tint != 0.0 {
        return None;
    }
    let has_log = !prep.log_l.data.is_empty();
    let [vx, vy, vw, vh] = fp.view;
    Some(ScenePlanes {
        display: display_params(&fp, &effective, req),
        scene: SceneParams {
            gain: fp.gain,
            ev: fp.ev,
            highlights: fp.hl,
            shadows: fp.sh,
            clarity: fp.clar,
            texture: fp.tex,
            dehaze: fp.dehaze,
            sharpen: fp.sharpen,
            sharpen_mask: fp.sharpen_mask,
            air: fp.air,
            air_pre: fp.air_pre,
        },
        width: prep.img.width,
        height: prep.img.height,
        origin: [vx as usize, vy as usize],
        frame: [vw as usize, vh as usize],
        log_l: has_log.then(|| prep.log_l.clone()),
        base: has_log.then(|| prep.base.clone()),
        clarity: prep.clarity_blur.clone(),
        texture: prep.texture_blur.clone(),
        dark: prep.dark.clone(),
        img: prep.img,
    })
}
