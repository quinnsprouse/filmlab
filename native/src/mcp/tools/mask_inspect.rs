use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use filmlab_engine::core::{self, Decoded, DevelopSettings};
use filmlab_engine::darkroom::DepthMap;
use gpui_kit::{AppContext, AsyncApp};
use serde::Deserialize;
use serde_json::{Value, json};

use super::app::strip;
use super::look::{self, Pick, Shot};
use super::{Answer, Output, args};
use crate::film::FilmSettings;
use crate::masks::segment;
use crate::masks::visualize::{self, DEFAULT_OVERLAY_COLOR, DEFAULT_OVERLAY_OPACITY, MaskInspectView, MatteStats};
use crate::mcp::session::{Held, Hub, NO_PHOTO};
use crate::settings::Settings;
use crate::ui::driver::Driver;

/// The size a mask's alpha is measured at: enough for its coverage and box, and quick to draw.
pub(super) const ANALYSIS: u32 = 256;
/// A mask view's long edge unless asked: about 350 image tokens, enough to judge an edge.
const VIEW_EDGE: u32 = 512;
/// The long edge of the image people are found in and portrait masks are made from.
const PORTRAIT_EDGE: u32 = 1024;
const PEOPLE_EDGE: u32 = 768;
const DEPTH_EDGE: u32 = 512;
const LABEL: [u8; 4] = [255, 214, 0, 255];
pub(super) const NO_DEPTH: &str = "install Depth Pro 2 (or set FILMLAB_DEPTH=synthetic), or select by tone, colour or object with luminanceRange, colorRange or sam3 masks";

/// A component of a mask in a few words: how it combines, what it selects and whether it's inverted.
fn component_name(c: &Value) -> String {
    let shape = &c["shape"];
    let kind = shape["kind"].as_str().unwrap_or("mask");
    let what = match kind {
        "prompt" => shape["text"].as_str().filter(|t| !t.is_empty()).map_or_else(|| kind.to_string(), |t| format!("prompt {t}")),
        "depthRange" => format!("depthRange {}-{}", look::round(shape["lo"].as_f64().unwrap_or(0.0), 3), look::round(shape["hi"].as_f64().unwrap_or(1.0), 3)),
        _ => kind.to_string(),
    };
    let op = match c["op"].as_str() {
        Some("subtract") => "subtract ",
        Some("intersect") => "intersect ",
        _ => "",
    };
    let inverted = if c["invert"].as_bool() == Some(true) { " inverted" } else { "" };
    format!("{op}{what}{inverted}")
}

/// The masks of an edit in stack order, without the fields at their defaults.
fn mask_list(settings: &Value) -> Vec<Value> {
    settings["masks"].as_array().map_or_else(Vec::new, |masks| {
        masks
            .iter()
            .map(|m| {
                strip(json!({
                    "id": m["id"],
                    "name": m["name"],
                    "visible": (m["visible"].as_bool() == Some(false)).then_some(false),
                    "invert": (m["invert"].as_bool() == Some(true)).then_some(true),
                    "components": m["components"].as_array().map(|c| c.iter().map(component_name).collect::<Vec<_>>()),
                }))
            })
            .collect()
    })
}

/// Mask `id` of an edit, or what the edit's masks are.
pub(super) fn find_mask(settings: &Value, id: u32) -> Result<&Value, String> {
    let masks = settings["masks"].as_array().map_or(&[][..], Vec::as_slice);
    masks.iter().find(|m| m["id"].as_u64() == Some(u64::from(id))).ok_or_else(|| {
        if masks.is_empty() {
            return format!("no mask {id}: the photo has no masks; edit action mask with a source makes one");
        }
        let known: Vec<String> = masks.iter().map(|m| format!("{} {}", m["id"], m["name"].as_str().unwrap_or_default())).collect();
        format!("no mask {id}; the masks are {}", known.join(", "))
    })
}

/// `settings` with mask `id` shown, since a hidden mask's alpha is looked at all the same, and given `component`,
/// made of that component alone.
pub(super) fn showing(settings: &Value, id: u32, component: Option<usize>) -> Result<Value, String> {
    find_mask(settings, id)?;
    let mut out = settings.clone();
    let mask = out["masks"].as_array_mut().and_then(|masks| masks.iter_mut().find(|m| m["id"].as_u64() == Some(u64::from(id)))).ok_or(NO_PHOTO)?;
    mask["visible"] = json!(true);
    if let Some(k) = component {
        let parts = mask["components"].as_array().cloned().unwrap_or_default();
        let mut one = parts.get(k).cloned().ok_or_else(|| format!("mask {id} has components 0 to {}", parts.len().saturating_sub(1)))?;
        one["op"] = json!("add");
        mask["components"] = json!([one]);
    }
    Ok(out)
}

pub(super) fn inspect_view(name: &str) -> Result<MaskInspectView, String> {
    MaskInspectView::from_name(name).ok_or_else(|| format!("unknown overlay {name}; overlays are {}", MaskInspectView::ALL.map(MaskInspectView::as_name).join(", ")))
}

/// One picture of a mask: which mask, drawn how, the whole frame within `edge` or `region` of it.
#[derive(Clone, Copy)]
pub(super) struct Drawn {
    pub id: u32,
    pub how: MaskInspectView,
    pub edge: u32,
    pub region: Option<[f64; 4]>,
}

/// Mask `drawn.id` of the edit `settings` with `film`, drawn as `drawn` says.
pub(super) async fn view(held: &Held, driver: &Driver, cx: &mut AsyncApp, (settings, film): (&Value, Option<&FilmSettings>), drawn: Drawn) -> Result<Shot, String> {
    let overlay = drawn.how.to_engine_overlay(Some(drawn.id), DEFAULT_OVERLAY_COLOR, DEFAULT_OVERLAY_OPACITY);
    let (job, frame) = look::framing(held, driver, cx, drawn.edge, drawn.region, &Pick::Edit(settings, film), true).await?;
    look::draw_with_overlay(job, frame, Some(overlay), cx).await
}

/// Mask `id`'s alpha under `settings`, white on black, within `edge` or in `region`.
pub(super) async fn matte(held: &Held, driver: &Driver, cx: &mut AsyncApp, settings: &Value, id: u32, (edge, region): (u32, Option<[f64; 4]>)) -> Result<Shot, String> {
    view(held, driver, cx, (settings, None), Drawn { id, how: MaskInspectView::Matte, edge, region }).await
}

pub(super) fn stats_of(shot: &Shot) -> MatteStats {
    visualize::matte_stats_from_rgba(&shot.rgba, shot.width, shot.height)
}

/// How much of the frame mask `id` of `settings` covers, how softly, and where.
pub(super) async fn coverage(held: &Held, driver: &Driver, cx: &mut AsyncApp, settings: &Value, id: u32) -> Result<MatteStats, String> {
    let shown = showing(settings, id, None)?;
    Ok(stats_of(&matte(held, driver, cx, &shown, id, (ANALYSIS, None)).await?))
}

pub(super) fn bbox_json(bbox: Option<[f64; 4]>) -> Value {
    json!(bbox.map(|b| b.map(|v| look::round(v, 3))))
}

/// A mask's numbers: the share of the frame it covers (alpha-weighted), its box and the share of it that's soft edge.
pub(super) fn stats_json(s: &MatteStats) -> Value {
    json!({"coverage_pct": look::round(s.coverage_pct, 2), "bbox": bbox_json(s.bbox), "soft_edge_pct": s.bbox.map(|_| look::round(s.soft_edge_pct, 1))})
}

/// Where a mask picture looks: `region` when given, the whole frame for focus "frame", else around `bbox` with a margin.
pub(super) fn framed(region: Option<[f64; 4]>, focus: Option<&str>, bbox: Option<[f64; 4]>, frame: [f64; 2]) -> Result<Option<[f64; 4]>, String> {
    match (region, focus) {
        (Some(area), _) => Ok(Some(look::ordered(area)?)),
        (None, Some("frame")) => Ok(None),
        (None, None | Some("mask")) => Ok(bbox.map(|b| visualize::auto_crop_region(b, frame[0].round() as u32, frame[1].round() as u32))),
        (None, Some(other)) => Err(format!("focus is mask or frame, not {other}")),
    }
}

/// Whether a mask picture is a PNG: as asked, else for every view but a whole-frame rubylith.
pub(super) fn lossless(format: Option<&str>, how: MaskInspectView, cropped: bool) -> Result<bool, String> {
    match format {
        Some("png") => Ok(true),
        Some("jpeg") => Ok(false),
        Some(other) => Err(format!("format is png or jpeg, not {other}")),
        None => Ok(cropped || matches!(how, MaskInspectView::OnBlack | MaskInspectView::OnWhite | MaskInspectView::Matte | MaskInspectView::Contour)),
    }
}

/// The frame a picture of `frame` (its size) shows, its size, and how many of the frame's pixels each of its covers.
pub(super) fn placed(region: Option<[f64; 4]>, frame: [f64; 2], shot: &Shot) -> Value {
    let span = region.map_or(1.0, |[x0, _, x1, _]| x1 - x0);
    json!({
        "region": region.map(|r| r.map(|v| look::round(v, 4))),
        "size": [shot.width, shot.height],
        "px_per_output": look::round(span * frame[0] / f64::from(shot.width.max(1)), 2),
    })
}

pub(super) fn merge(out: &mut Value, more: Value) {
    if let (Value::Object(out), Value::Object(more)) = (out, more) {
        out.extend(more);
    }
}

pub(super) fn encode(shot: &Shot, lossless: bool) -> Result<Vec<u8>, String> {
    if lossless { look::png(shot) } else { look::jpeg(shot, 85) }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MaskLook {
    photo: Option<String>,
    to: Option<Value>,
    region: Option<[f64; 4]>,
    max_edge: Option<u32>,
    id: Option<u32>,
    trial: Option<String>,
    component: Option<usize>,
    overlay: Option<String>,
    focus: Option<String>,
    format: Option<String>,
    detail: Option<bool>,
}

impl MaskLook {
    fn picture_only(&self) -> Option<&'static str> {
        [("region", self.region.is_some()), ("edge", self.max_edge.is_some()), ("focus", self.focus.is_some()), ("format", self.format.is_some())]
            .into_iter()
            .find(|(_, given)| *given)
            .map(|(name, _)| name)
    }
}

/// What feeds each component of `mask`: the models and refiners its alpha comes from.
fn refiners(mask: &Value) -> Vec<&'static str> {
    let mut found: Vec<&'static str> = mask["components"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|c| match c["shape"]["kind"].as_str() {
            Some("prompt" | "object") => Some("sam3"),
            Some("depthRange") => Some("depth"),
            Some("sky" | "subject" | "background" | "people" | "landscape") => Some("semantics"),
            _ => None,
        })
        .collect();
    if mask["refine"].as_f64().is_some_and(|r| r > 0.0) {
        found.push("guided");
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// `look mask`: the photo's masks, one mask's numbers, or a picture of it.
pub async fn mask(hub: &Rc<Hub>, driver: &Driver, cx: &mut AsyncApp, value: Value) -> Answer {
    let p: MaskLook = args(value)?;
    let how = p.overlay.as_deref().map(inspect_view).transpose()?;
    if p.trial.is_some() && p.to.is_some() {
        return Err("a trial is one state of the photo, so look at it without to".into());
    }
    if let (None, Some(name)) = (how, p.picture_only()) {
        return Err(format!("{name} frames the overlay picture; give args.overlay too"));
    }
    let held = hub.hold(driver, cx, p.photo.as_deref()).await?;
    let photo = held.id(driver, cx).ok_or(NO_PHOTO)?;
    let now = look::State::now(&held, driver, cx)?;
    let state = now.digest(&photo);
    let (settings, film, id) = match (&p.trial, &p.to) {
        (Some(handle), _) => {
            let trial = hub.get_trial(handle)?;
            trial.fresh(handle, &photo, &state)?;
            (trial.settings, trial.film, Some(p.id.unwrap_or(trial.mask_id)))
        }
        (None, Some(at)) => {
            let (settings, film) = super::compare::edit_at(&held, driver, cx, at)?;
            (settings, film, p.id)
        }
        (None, None) => (now.settings, now.film, p.id),
    };
    let Some(id) = id else {
        if how.is_some() || p.component.is_some() || p.detail.is_some() {
            return Err("give args.id, a mask from this list, to measure or draw it".into());
        }
        let mut out = json!({"photo": photo, "state": state});
        out["masks"] = json!(mask_list(&settings));
        return Ok(Output::json(out));
    };
    let mask = find_mask(&settings, id)?.clone();
    let shown = showing(&settings, id, p.component)?;
    let stats = stats_of(&matte(&held, driver, cx, &shown, id, (ANALYSIS, None)).await?);
    let mut out = json!({"photo": photo, "state": state, "id": id, "component": p.component, "hidden": (mask["visible"].as_bool() == Some(false)).then_some(true)});
    merge(&mut out, stats_json(&stats));
    if p.detail == Some(true) {
        let mut parts = Vec::new();
        for (k, c) in mask["components"].as_array().cloned().unwrap_or_default().iter().enumerate() {
            let alone = showing(&settings, id, Some(k))?;
            let part = stats_of(&matte(&held, driver, cx, &alone, id, (ANALYSIS, None)).await?);
            parts.push(strip(json!({"component": k, "is": component_name(c), "coverage_pct": look::round(part.coverage_pct, 2), "edge": c["shape"]["edge"].as_f64().filter(|e| *e != 0.0)})));
        }
        out["detail"] = strip(json!({"components": parts, "refine": mask["refine"].as_f64().filter(|r| *r > 0.0), "refiners": refiners(&mask), "inverted": (mask["invert"].as_bool() == Some(true)).then_some(true)}));
    }
    let Some(how) = how else { return Ok(Output::json(strip(out))) };
    let facts = held.read(driver, cx, |e| e.facts.cloned()).flatten().ok_or(NO_PHOTO)?;
    let frame = look::frame_size(&facts, &shown, true)?;
    let region = framed(p.region, p.focus.as_deref(), stats.bbox, frame)?;
    let lossless = lossless(p.format.as_deref(), how, region.is_some())?;
    let edge = p.max_edge.unwrap_or(VIEW_EDGE).clamp(64, 2048);
    let shot = view(&held, driver, cx, (&shown, film.as_ref()), Drawn { id, how, edge, region }).await?;
    drop(held);
    out["overlay"] = json!(how.as_name());
    merge(&mut out, placed(region, frame, &shot));
    let image = cx.background_spawn(async move { encode(&shot, lossless) }).await?;
    Ok(Output::json(strip(out)).with_image(image))
}

/// The image people are found in and portrait masks are made from: the photo uncropped as SAM 3 sees it (its
/// defaults, in its orientation and exposure), within 1024 px, so the people `look people` numbers are the ones a
/// portrait source names.
pub(super) struct Portrait {
    pub path: PathBuf,
    pub shot: Arc<Shot>,
    pub decoded: Option<Decoded>,
    pub settings: DevelopSettings,
    pub look_hash: u64,
}

pub(super) async fn portrait_input(held: &Held, driver: &Driver, cx: &mut AsyncApp) -> Result<Portrait, String> {
    let (defaults, current) = held.read(driver, cx, |e| (e.before(), e.settings())).ok_or(NO_PHOTO)?;
    let defaults = Settings::parse(&defaults.ok_or("the photo's defaults aren't known")?)?;
    let current = Settings::parse(&current)?;
    let (settings, look_hash) = crate::semantics::sam3::sam3_render_settings(&defaults, Some(&current));
    let value = Settings::from(settings.clone()).to_value();
    let (job, frame) = look::framing(held, driver, cx, PORTRAIT_EDGE, None, &Pick::Edit(&value, None), false).await?;
    let path = job.path.clone().ok_or("the photo's file isn't known")?;
    let (engine, key) = (job.engine.clone(), job.key.clone());
    let shot = Arc::new(look::draw(job, frame, cx).await?);
    let decoded = cx.background_spawn(async move { engine.lock().ok().and_then(|e| e.decoded(&key)) }).await;
    Ok(Portrait { path, shot, decoded, settings, look_hash })
}

/// The people found in a portrait input, left to right: their boxes `[x0, y0, x1, y1]` (0-1 of the uncropped photo)
/// and the revision a portrait source checks they haven't changed from.
pub(super) struct People {
    pub rev: String,
    pub boxes: Vec<[f64; 4]>,
}

pub(super) async fn find_people(input: &Portrait, cx: &mut AsyncApp) -> Result<People, String> {
    let (path, shot) = (input.path.clone(), input.shot.clone());
    cx.background_spawn(async move {
        let found = segment::detected_people(&path, &shot.rgba, shot.width as usize, shot.height as usize).ok_or("finding people needs Apple Vision, which didn't answer for this photo")?;
        let boxes = found.person_instances.iter().map(|p| p.box_norm.map(f64::from)).map(|[x, y, w, h]| [x, y, x + w, y + h]).collect();
        Ok(People { rev: segment::people_revision(&path, &found), boxes })
    })
    .await
}

/// `shot` within `edge` with each person's box outlined and numbered as `look people` numbers them.
fn labelled(shot: &Shot, boxes: &[[f64; 4]], edge: u32) -> Shot {
    let s = (f64::from(edge) / f64::from(shot.width.max(shot.height).max(1))).min(1.0);
    let (w, h) = ((f64::from(shot.width) * s).round().max(1.0) as u32, (f64::from(shot.height) * s).round().max(1.0) as u32);
    let source = image::RgbaImage::from_raw(shot.width, shot.height, shot.rgba.clone()).unwrap_or_default();
    let mut canvas = image::imageops::resize(&source, w, h, image::imageops::FilterType::Triangle).into_raw();
    let (wu, hu) = (w as usize, h as usize);
    let line = (wu.max(hu) / 320).max(2);
    let scale = (wu.max(hu) / 200).max(2);
    for (i, b) in boxes.iter().enumerate() {
        let at = |v: f64, size: usize| ((v.clamp(0.0, 1.0) * size as f64).round() as usize).min(size.saturating_sub(1));
        let (x0, y0, x1, y1) = (at(b[0], wu), at(b[1], hu), at(b[2], wu), at(b[3], hu));
        let (bw, bh) = (x1.saturating_sub(x0).max(line), y1.saturating_sub(y0).max(line));
        look::fill(&mut canvas, wu, x0, y0, bw, line, LABEL);
        look::fill(&mut canvas, wu, x0, (y0 + bh).saturating_sub(line), bw, line, LABEL);
        look::fill(&mut canvas, wu, x0, y0, line, bh, LABEL);
        look::fill(&mut canvas, wu, (x0 + bw).saturating_sub(line), y0, line, bh, LABEL);
        look::number(&mut canvas, wu, x0 + line, y0 + line, i + 1, scale);
    }
    Shot { rgba: canvas, width: w, height: h }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeopleLook {
    photo: Option<String>,
    max_edge: Option<u32>,
    labels: Option<bool>,
}

/// `look people`: the people in the photo, numbered left to right as a portrait source names them.
pub async fn people(hub: &Rc<Hub>, driver: &Driver, cx: &mut AsyncApp, value: Value) -> Answer {
    let p: PeopleLook = args(value)?;
    if p.max_edge.is_some() && p.labels != Some(true) {
        return Err("edge sizes the labelled picture; give args.labels: true".into());
    }
    let held = hub.hold(driver, cx, p.photo.as_deref()).await?;
    let photo = held.id(driver, cx).ok_or(NO_PHOTO)?;
    let state = look::State::now(&held, driver, cx)?.digest(&photo);
    let input = portrait_input(&held, driver, cx).await?;
    drop(held);
    let found = find_people(&input, cx).await?;
    let listed: Vec<Value> = found.boxes.iter().enumerate().map(|(i, b)| json!({"id": i + 1, "bbox": b.map(|v| look::round(v, 3))})).collect();
    let out = Output::json(json!({"photo": photo, "state": state, "people_rev": found.rev, "people": listed}));
    if p.labels != Some(true) || found.boxes.is_empty() {
        return Ok(out);
    }
    let edge = p.max_edge.unwrap_or(PEOPLE_EDGE).clamp(128, 2048);
    let image = cx.background_spawn(async move { look::jpeg(&labelled(&input.shot, &found.boxes, edge), 85) }).await?;
    Ok(out.with_image(image))
}

/// The depth map as grey, black at z 0 and white at z 1, `region` of it (0-1 of the uncropped photo) within `edge`.
fn depth_picture(map: &DepthMap, region: Option<[f64; 4]>, edge: u32) -> Shot {
    let (w, h, z) = core::normalized_depth_plane(map);
    let [x0, y0, x1, y1] = region.unwrap_or([0.0, 0.0, 1.0, 1.0]);
    let (left, top) = ((x0 * w as f64) as usize, (y0 * h as f64) as usize);
    let (cw, ch) = ((((x1 - x0) * w as f64).round() as usize).clamp(1, w.max(1)), (((y1 - y0) * h as f64).round() as usize).clamp(1, h.max(1)));
    let mut grey = image::GrayImage::new(cw as u32, ch as u32);
    for (x, y, px) in grey.enumerate_pixels_mut() {
        let at = (top + y as usize).min(h.saturating_sub(1)) * w + (left + x as usize).min(w.saturating_sub(1));
        px.0 = [(z.get(at).copied().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0).round() as u8];
    }
    let s = f64::from(edge) / cw.max(ch) as f64;
    let (ow, oh) = (((cw as f64 * s).round() as u32).max(1), ((ch as f64 * s).round() as u32).max(1));
    let fitted = image::imageops::resize(&grey, ow, oh, image::imageops::FilterType::Triangle);
    Shot { rgba: fitted.pixels().flat_map(|p| [p.0[0], p.0[0], p.0[0], 255]).collect(), width: ow, height: oh }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DepthLook {
    photo: Option<String>,
    region: Option<[f64; 4]>,
    max_edge: Option<u32>,
    points: Option<Vec<[f64; 2]>>,
    map: Option<bool>,
}

pub async fn depth(hub: &Rc<Hub>, driver: &Driver, cx: &mut AsyncApp, value: Value) -> Answer {
    let p: DepthLook = args(value)?;
    let drawn = p.map == Some(true);
    if p.points.as_ref().is_none_or(Vec::is_empty) && !drawn {
        return Err("look depth samples args.points [[x, y], ...] (0-1 of the uncropped photo) and/or draws args.map: true".into());
    }
    if (p.region.is_some() || p.max_edge.is_some()) && !drawn {
        return Err("region and edge frame the depth map; give args.map: true".into());
    }
    let points = p.points.unwrap_or_default();
    if points.iter().flatten().any(|v| !(0.0..=1.0).contains(v)) {
        return Err("points are [x, y], each 0-1 of the uncropped photo".into());
    }
    let region = p.region.map(look::ordered).transpose()?;
    let edge = p.max_edge.unwrap_or(DEPTH_EDGE).clamp(64, 2048);
    let held = hub.hold(driver, cx, p.photo.as_deref()).await?;
    let photo = held.id(driver, cx).ok_or(NO_PHOTO)?;
    let state = look::State::now(&held, driver, cx)?.digest(&photo);
    let job = held.render_job(driver, cx, false, false).await?;
    drop(held);
    let (samples, relative, picture) = cx
        .background_spawn(async move {
            let map = look::load_depth_for_photo(&job).map_err(|e| format!("no depth map for this photo ({e}); {NO_DEPTH}"))?;
            let engine = job.engine.lock().map_err(|e| e.to_string())?;
            let samples: Vec<Value> = points
                .iter()
                .map(|[x, y]| {
                    let Some((z, m)) = engine.depth_sample(&job.key, *x, *y) else { return Value::Null };
                    let mut sample = json!({"z": look::round(f64::from(z), 3)});
                    if !map.relative {
                        sample["m"] = json!(look::round(f64::from(m), 2));
                    }
                    sample
                })
                .collect();
            let picture = drawn.then(|| look::png(&depth_picture(&map, region, edge))).transpose()?;
            Ok::<_, String>((samples, map.relative, picture))
        })
        .await?;
    let mut out = json!({"photo": photo, "state": state, "samples": samples});
    if relative {
        out["relative"] = json!(true);
    }
    let Some(png) = picture else { return Ok(Output::json(strip(out))) };
    out["map"] = json!("black z 0, white z 1");
    out["region"] = json!(region.map(|r| r.map(|v| look::round(v, 4))));
    Ok(Output::json(strip(out)).with_image(png))
}
