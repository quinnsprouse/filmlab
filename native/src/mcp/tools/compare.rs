use std::rc::Rc;

use gpui_kit::{AppContext, AsyncApp};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::app::strip;
use super::look::{self, Pick, Shot};
use super::mask_inspect::{self, ANALYSIS, Drawn};
use super::{Answer, Output, args, curve, edit, mask_author, scopes};
use crate::film::FilmSettings;
use crate::masks::visualize::MaskInspectView;
use crate::mcp::session::{Edit, Held, Hub, NO_PHOTO};
use crate::settings::Settings;
use crate::ui::driver::Driver;

/// The colour difference (CIE76 ΔE) at which a pixel counts as changed: well under what the eye notices side by
/// side (about 2.3), and above what rounding to 8 bits moves.
const CHANGED: f64 = 1.0;
const GRID: usize = 4;
const STATES: &str = "from and to take a history step, \"previous\", \"current\", \"before\" or a snapshot name";
/// The least change in a mask's alpha that counts as the mask moving there.
const ALPHA_MOVED: f32 = 0.05;
/// A mask pair's panel and heat picture long edges: each panel near 300 image tokens.
const PAIR_EDGE: u32 = 448;
const HEAT_EDGE: u32 = 512;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compare {
    photo: Option<String>,
    from: Option<Value>,
    to: Option<Value>,
    values: Option<Map<String, Value>>,
    curve: Option<Value>,
    region: Option<[f64; 4]>,
    max_edge: Option<u32>,
    image: Option<String>,
    detail: Option<bool>,
    mask: Option<u32>,
    patch: Option<Value>,
    channel: Option<String>,
    overlay: Option<String>,
    focus: Option<String>,
    format: Option<String>,
}

impl Compare {
    fn masked(&self) -> bool {
        self.mask.is_some() || self.patch.is_some()
    }

    /// The first argument given that only a mask comparison reads.
    fn mask_only(&self) -> Option<&'static str> {
        [("channel", self.channel.is_some()), ("overlay", self.overlay.is_some()), ("focus", self.focus.is_some()), ("format", self.format.is_some())].into_iter().find(|(_, given)| *given).map(|(name, _)| name)
    }
}

#[derive(Clone)]
enum State {
    Step(usize),
    Current,
    Previous,
    Before,
    Snapshot(String),
}

fn state(v: &Value) -> Result<State, String> {
    match v {
        Value::Number(n) => n.as_u64().and_then(|n| usize::try_from(n).ok()).map(State::Step).ok_or_else(|| STATES.into()),
        Value::String(s) => Ok(match s.trim() {
            "current" => State::Current,
            "previous" => State::Previous,
            "before" => State::Before,
            name => name.parse().map_or_else(|_| State::Snapshot(name.to_string()), State::Step),
        }),
        _ => Err(STATES.into()),
    }
}

/// The held photo's edit as the comparison needs it.
struct Now {
    id: String,
    settings: Settings,
    film: Option<FilmSettings>,
    before: Option<Settings>,
    facts: Option<Value>,
    steps: Vec<(String, Settings, Option<FilmSettings>)>,
    cursor: usize,
}

impl Now {
    fn of(e: &Edit<'_>) -> Now {
        Now {
            id: e.id.to_string(),
            settings: e.current.clone(),
            film: e.film.cloned(),
            before: e.opened.cloned(),
            facts: e.facts.cloned(),
            steps: e.history.iter().map(|s| (s.label.clone(), s.settings.clone(), s.film.clone())).collect(),
            cursor: e.cursor,
        }
    }
}

/// One side of a comparison: what to call it and the edit to render.
struct Side {
    name: String,
    settings: Value,
    film: Option<FilmSettings>,
}

fn side(state: State, now: &Now, driver: &Driver, cx: &mut AsyncApp) -> Result<Side, String> {
    let step = |i: usize| {
        let (label, settings, film) = now.steps.get(i).ok_or_else(|| format!("no step {i}; steps are 0..{}", now.steps.len().saturating_sub(1)))?;
        Ok::<Side, String>(Side { name: format!("step {i}: {label}"), settings: settings.to_value(), film: film.clone() })
    };
    match state {
        State::Step(i) => step(i),
        State::Current => Ok(Side { name: format!("current, step {}", now.cursor), settings: now.settings.to_value(), film: now.film.clone() }),
        State::Previous if now.cursor == 0 => Err("no previous step: the photo is at step 0 (as opened); compare from \"before\" or a snapshot".into()),
        State::Previous => step(now.cursor - 1),
        State::Before => now.before.as_ref().map(|settings| Side { name: "before: unedited defaults, no film".into(), settings: settings.to_value(), film: None }).ok_or_else(|| "the photo's state before editing isn't known".into()),
        State::Snapshot(name) => edit::snapshot(driver, cx, &now.id, &name).map(|(settings, film)| Side { name: format!("snapshot {name}"), settings, film }),
    }
}

/// The held photo's edit at `at`: a history step, "previous", "current", "before" or a snapshot.
pub(super) fn edit_at(held: &Held, driver: &Driver, cx: &mut AsyncApp, at: &Value) -> Result<(Value, Option<FilmSettings>), String> {
    let now = held.read(driver, cx, |e| Now::of(&e)).ok_or(NO_PHOTO)?;
    let side = side(state(at)?, &now, driver, cx)?;
    Ok((side.settings, side.film))
}

pub fn curve_at(held: &Held, driver: &Driver, cx: &mut AsyncApp, at: &Value) -> Result<(String, Value), String> {
    let now = held.read(driver, cx, |e| Now::of(&e)).ok_or(NO_PHOTO)?;
    let side = side(state(at)?, &now, driver, cx)?;
    Ok((side.name, side.settings["curve"].clone()))
}

/// `side` with `values` and a curve set as an edit would, without saving anything.
fn tried(side: Side, values: Option<&Map<String, Value>>, shape: Option<&Value>, facts: &Value) -> Result<(Side, Vec<String>), String> {
    let (settings, mut clamped) = match values {
        Some(values) => edit::with_values(&side.settings, values, facts)?,
        None => (side.settings.clone(), Vec::new()),
    };
    let (settings, label) = match shape {
        Some(shape) => {
            let curved = curve::with_curve(&settings, shape, facts)?;
            clamped.extend(curved.tally.clamped);
            (curved.settings, Some(curved.label))
        }
        None => (settings, None),
    };
    let names: Vec<String> = values.into_iter().flat_map(|v| v.keys().cloned()).chain(label).collect();
    Ok((Side { name: format!("{} + {}", side.name, names.join(", ")), settings, film: side.film }, clamped))
}

#[derive(Clone, Copy)]
enum Picture {
    Heat,
    Pair,
    None,
}

fn picture(name: Option<&str>) -> Result<Picture, String> {
    match name.unwrap_or("heat") {
        "heat" => Ok(Picture::Heat),
        "pair" => Ok(Picture::Pair),
        "none" => Ok(Picture::None),
        other => Err(format!("unknown image {other}; heat, pair or none")),
    }
}

/// `b - a` for every number in two values of the same shape, rounded.
fn delta(a: &Value, b: &Value) -> Value {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => Value::Object(a.iter().filter_map(|(k, va)| Some((k.clone(), delta(va, b.get(k)?)))).collect()),
        (Value::Array(a), Value::Array(b)) => Value::Array(a.iter().zip(b).map(|(a, b)| delta(a, b)).collect()),
        (Value::Number(a), Value::Number(b)) => json!(look::round(b.as_f64().unwrap_or(0.0) - a.as_f64().unwrap_or(0.0), 3)),
        _ => Value::Null,
    }
}

/// Colourfulness for its lightness: mean chroma over L* of the pixels that aren't near black, so brightening alone
/// barely moves it.
fn saturation(labs: &[[f64; 3]]) -> f64 {
    let lit: Vec<f64> = labs.iter().filter(|c| c[0] >= 10.0).map(|c| c[1].hypot(c[2]) / c[0]).collect();
    lit.iter().sum::<f64>() / lit.len().max(1) as f64
}

fn percent(a: f64, b: f64) -> f64 {
    if a > 1e-6 { look::round((b / a - 1.0) * 100.0, 1) } else { 0.0 }
}

/// Where the changed pixels are: the box around them (0-1 of the frame) and the mean ΔE of each cell of a grid,
/// top row first.
fn extent(de: &[f64], width: usize) -> (Option<[f64; 4]>, Vec<Vec<f64>>) {
    let height = de.len() / width.max(1);
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
    let mut cells = [[(0.0, 0usize); GRID]; GRID];
    for (i, d) in de.iter().enumerate() {
        let (x, y) = (i % width, i / width);
        let cell = &mut cells[y * GRID / height.max(1)][x * GRID / width.max(1)];
        cell.0 += d;
        cell.1 += 1;
        if *d >= CHANGED {
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
        }
    }
    let (w, h) = (width.max(1) as f64, height.max(1) as f64);
    let bbox = (x0 != usize::MAX).then(|| [x0 as f64 / w, y0 as f64 / h, x1 as f64 / w, y1 as f64 / h].map(|v| look::round(v, 3)));
    let grid = cells.iter().map(|row| row.iter().map(|(sum, n)| look::round(sum / (*n).max(1) as f64, 1)).collect()).collect();
    (bbox, grid)
}

fn spread(m: &Value) -> f64 {
    m["luma"]["p95"].as_f64().unwrap_or(0.0) - m["luma"]["p5"].as_f64().unwrap_or(0.0)
}

/// Whether two edits put the photo's pixels in different places (crop, straightening, orientation, transforms, lens
/// distortion), so a pixel diff mixes moved content with any change of tone or colour.
pub fn moved(a: &Value, b: &Value) -> bool {
    ["crop", "geometry", "orientation"].iter().any(|k| a[k] != b[k]) || ["distortion", "profile_distortion", "lens_profile"].iter().any(|k| a["optics"][k] != b["optics"][k])
}

/// The colour cast change of the pixels that were near neutral in the first render, in a* and b*, and their share of
/// the frame. Their shift is fitted as a common offset plus a push away from grey: a white balance change moves every
/// pixel by the same offset, more saturation pushes each pixel along its own colour, so only the offset is the cast.
struct Neutral {
    a: f64,
    b: f64,
    share: f64,
}

impl Neutral {
    fn of(lab_a: &[[f64; 3]], lab_b: &[[f64; 3]]) -> Neutral {
        let moves: Vec<[f64; 4]> = lab_a
            .iter()
            .zip(lab_b)
            .filter(|(p, _)| p[1].hypot(p[2]) < 12.0 && (20.0..90.0).contains(&p[0]))
            .map(|(p, q)| [p[1], p[2], q[1] - p[1], q[2] - p[2]])
            .collect();
        let n = moves.len().max(1) as f64;
        let mean = |f: &dyn Fn(&[f64; 4]) -> f64| moves.iter().map(f).sum::<f64>() / n;
        let (pa, pb, da, db) = (mean(&|m| m[0]), mean(&|m| m[1]), mean(&|m| m[2]), mean(&|m| m[3]));
        let spread = mean(&|m| (m[0] - pa).powi(2) + (m[1] - pb).powi(2));
        let push = if spread > 1e-9 { mean(&|m| (m[0] - pa) * (m[2] - da) + (m[1] - pb) * (m[3] - db)) / spread } else { 0.0 };
        Neutral { a: da - push * pa, b: db - push * pb, share: moves.len() as f64 / lab_a.len().max(1) as f64 * 100.0 }
    }

    // why: with few neutral pixels the frame's mean colour stands in, though it also moves with exposure and saturation
    fn cast(&self, lab_mean: &Value) -> (f64, f64) {
        if self.share >= 2.0 { (self.b, self.a) } else { (lab_mean[2].as_f64().unwrap_or(0.0), lab_mean[1].as_f64().unwrap_or(0.0)) }
    }
}

/// The measured shifts the summary reads. `strength` is the p95 ΔE of the changed pixels alone, so a strong change
/// to a small area reads as strong.
struct Signals {
    brightness: f64,
    contrast: f64,
    warmth: f64,
    magenta: f64,
    saturation: f64,
    detail: f64,
    changed: f64,
    area: f64,
    strength: f64,
}

impl Signals {
    fn strength(&self) -> &'static str {
        match self.strength {
            v if v < 2.3 => "faint",
            v if v < 5.0 => "subtle",
            v if v < 10.0 => "clear",
            _ => "strong",
        }
    }

    fn extent(&self) -> &'static str {
        if self.changed >= 80.0 {
            "everywhere"
        } else if self.area < 0.5 {
            "in a small area"
        } else {
            "in parts"
        }
    }

    /// The change in words; only what clears the noise.
    fn words(&self) -> Vec<&'static str> {
        let sign = |v: f64, limit: f64, up: &'static str, down: &'static str| {
            if v >= limit {
                Some(up)
            } else if v <= -limit {
                Some(down)
            } else {
                None
            }
        };
        [
            Some(self.strength()),
            sign(self.brightness, 0.01, "brighter", "darker"),
            sign(self.contrast, 0.02, "more contrast", "less contrast"),
            sign(self.warmth, 2.0, "warmer", "cooler"),
            sign(self.magenta, 2.0, "more magenta", "greener"),
            sign(self.saturation, 5.0, "more saturated", "less saturated"),
            sign(self.detail, 5.0, "more texture", "less texture"),
            Some(self.extent()),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// A darkened grey copy of `shot` with each changed pixel coloured from red to yellow to white as its ΔE nears
/// `scale`.
fn heat(shot: &Shot, de: &[f64], scale: f64) -> Shot {
    let rgba = shot
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(de)
        .flat_map(|(p, d)| {
            let base = look::luma(p) * 0.35;
            let t = (d / scale).clamp(0.0, 1.0);
            let hot = [(3.0 * t).min(1.0), (3.0 * t - 1.0).clamp(0.0, 1.0), (3.0 * t - 2.0).clamp(0.0, 1.0)];
            let alpha = if *d < CHANGED { 0.0 } else { 0.3 + 0.5 * t };
            let [r, g, b] = hot.map(|c| ((base * (1.0 - alpha) + c * alpha) * 255.0).round() as u8);
            [r, g, b, 255]
        })
        .collect();
    Shot { rgba, width: shot.width, height: shot.height }
}

fn pair(a: &Shot, b: &Shot) -> Shot {
    let (w, h) = (a.width as usize, a.height as usize);
    let mut rgba = Vec::with_capacity(w * h * 8);
    for y in 0..h {
        rgba.extend_from_slice(&a.rgba[y * w * 4..(y + 1) * w * 4]);
        rgba.extend_from_slice(&b.rgba[y * w * 4..(y + 1) * w * 4]);
    }
    Shot { rgba, width: a.width * 2, height: a.height }
}

/// Two renders of one frame measured against each other.
struct Diff {
    summary: String,
    identical: bool,
    changed: f64,
    strength: f64,
    everywhere: bool,
    was: Value,
    now: Value,
    detail: Value,
    de: Vec<f64>,
    scale: f64,
}

impl Diff {
    fn of(a: &Shot, b: &Shot, moved: bool) -> Diff {
        use rayon::prelude::*;
        let (pa, pb) = (a.rgba.as_chunks::<4>().0, b.rgba.as_chunks::<4>().0);
        let width = a.width as usize;
        let n = pa.len().max(1) as f64;
        let labs = |px: &[[u8; 4]]| px.par_iter().map(look::lab).collect::<Vec<_>>();
        let lumas = |px: &[[u8; 4]]| px.par_iter().map(look::luma).collect::<Vec<_>>();
        let ((lab_a, lab_b), (luma_a, luma_b)) = rayon::join(|| rayon::join(|| labs(pa), || labs(pb)), || rayon::join(|| lumas(pa), || lumas(pb)));
        let de: Vec<f64> = lab_a.par_iter().zip(&lab_b).map(|(p, q)| ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2)).sqrt()).collect();
        let (identical, max_channel) = pa
            .par_iter()
            .zip(pb)
            .map(|(x, y)| (x[..3] == y[..3], (0..3).map(|k| x[k].abs_diff(y[k])).max().unwrap_or(0)))
            .reduce(|| (true, 0), |(same_a, most_a), (same_b, most_b)| (same_a && same_b, most_a.max(most_b)));
        let mut moved_px: Vec<f64> = de.par_iter().copied().filter(|d| *d >= CHANGED).collect();
        let changed_count = moved_px.len();
        let changed = changed_count as f64 / n * 100.0;
        let [strength] = look::percentiles(&mut moved_px, [0.95]);
        let mut ranked = de.clone();
        let [de50, de95, de99] = look::percentiles(&mut ranked, [0.5, 0.95, 0.99]);
        let de_max = de.par_iter().copied().reduce(|| 0.0, f64::max);
        let drift = luma_a.par_iter().zip(&luma_b).map(|(x, y)| (y - x).abs()).sum::<f64>() / n;
        let ((ma, mb), neutral) = rayon::join(|| rayon::join(|| look::measure_precomputed(a, &luma_a, &lab_a), || look::measure_precomputed(b, &luma_b, &lab_b)), || Neutral::of(&lab_a, &lab_b));
        let shift = json!({
            "luma": delta(&ma["luma"], &mb["luma"]),
            "clip%": delta(&ma["clip%"], &mb["clip%"]),
            "lab_mean": delta(&ma["lab_mean"], &mb["lab_mean"]),
            "chroma": delta(&ma["chroma"], &mb["chroma"]),
            "neutral": {"a": look::round(neutral.a, 2), "b": look::round(neutral.b, 2), "share%": look::round(neutral.share, 1)},
        });
        let ((bbox, grid), ((saturation_a, saturation_b), (texture_a, texture_b))) = rayon::join(
            || extent(&de, width),
            || rayon::join(|| rayon::join(|| saturation(&lab_a), || saturation(&lab_b)), || rayon::join(|| scopes::texture(&luma_a, width), || scopes::texture(&luma_b, width))),
        );
        let (warmth, magenta) = neutral.cast(&shift["lab_mean"]);
        let signals = Signals {
            brightness: shift["luma"]["mean"].as_f64().unwrap_or(0.0),
            contrast: look::round(spread(&mb) - spread(&ma), 3),
            warmth,
            magenta,
            saturation: percent(saturation_a, saturation_b),
            detail: percent(texture_a, texture_b),
            changed,
            area: bbox.map_or(0.0, |[x0, y0, x1, y1]| (x1 - x0) * (y1 - y0)),
            strength,
        };
        let summary = match (moved, identical, changed_count == 0) {
            (false, true, _) => vec!["identical"],
            (false, false, true) => vec!["no visible change"],
            (false, false, false) => signals.words(),
            (true, true, _) => vec!["geometry changed", "nothing else"],
            (true, false, true) => vec!["geometry changed", "nothing else visible"],
            (true, false, false) => vec!["geometry changed", signals.strength(), signals.extent()],
        };
        let detail = json!({
            "identical": identical,
            "geometry_changed": moved,
            "changed%": look::round(changed, 3),
            "changed_px": changed_count,
            "dE": {"mean": look::round(de.par_iter().sum::<f64>() / n, 2), "p50": look::round(de50, 2), "p95": look::round(de95, 2), "max": look::round(de_max, 2), "changed_p95": look::round(signals.strength, 2)},
            "max_channel": max_channel,
            "shift": shift,
            "contrast": signals.contrast,
            "saturation%": signals.saturation,
            "detail%": signals.detail,
            "luma_moved": look::round(drift, 4),
            "where": {"bbox": bbox, "grid": grid},
        });
        Diff {
            summary: summary.join(", "),
            identical,
            changed,
            strength: signals.strength,
            everywhere: signals.extent() == "everywhere",
            was: ma,
            now: mb,
            detail,
            scale: de99.max(2.0 * CHANGED),
            de,
        }
    }

    /// The comparison in brief: what changed in words, how much and where, and the photo's numbers on each side.
    fn brief(&self) -> Value {
        let local = self.changed > 0.0 && !self.everywhere;
        json!({
            "summary": self.summary,
            "identical": self.identical.then_some(true),
            "changed%": look::round(self.changed, 1),
            "dE": look::round(self.strength, 1),
            "where": local.then(|| self.detail["where"].clone()),
            "was": look::glance(&self.was),
            "now": look::glance(&self.now),
        })
    }
}

/// What a change did, for an edit's answer: the change in words, as compare says it, and the photo's numbers now.
pub fn effect(a: &Shot, b: &Shot, moved: bool) -> Value {
    if (a.width, a.height) != (b.width, b.height) {
        return json!({"effect": format!("geometry changed: frame {}x{} to {}x{}", a.width, a.height, b.width, b.height), "now": look::glance(&look::measure(b))});
    }
    let d = Diff::of(a, b, moved);
    let (delta, now) = look::changes(&d.was, &d.now);
    let edge = b.width.max(b.height);
    let words = match d.summary.as_str() {
        "identical" => format!("unchanged at {edge} px"),
        "no visible change" => format!("slight, under what shows at {edge} px"),
        other => other.to_string(),
    };
    let mut out = json!({"effect": words});
    if !delta.is_empty() {
        out["delta"] = Value::Object(delta);
    }
    if !now.is_empty() {
        out["now"] = Value::Object(now);
    }
    out
}

fn diff(a: &Shot, b: &Shot, picture: Picture, moved: bool, detail: bool, lossless: bool) -> (Value, Option<Result<Vec<u8>, String>>) {
    let d = Diff::of(a, b, moved);
    let mut stats = if detail { d.detail.clone() } else { d.brief() };
    stats["size"] = json!([a.width, a.height]);
    if detail {
        stats["summary"] = json!(d.summary);
    }
    if matches!(picture, Picture::Heat) {
        stats["heat_full_at_dE"] = json!(look::round(d.scale, 1));
    }
    let encode = |shot: &Shot| if lossless { look::png(shot) } else { look::jpeg(shot, 80) };
    let image = match picture {
        Picture::Heat => Some(encode(&heat(b, &d.de, d.scale))),
        Picture::Pair => Some(encode(&pair(a, b))),
        Picture::None => None,
    };
    (stats, image)
}

/// A mask's alpha (0-1) from its white-on-black render, or none where the state has no such mask.
fn alpha(shot: Option<&Shot>, len: usize) -> Vec<f32> {
    shot.map_or_else(|| vec![0.0; len], |s| s.rgba.as_chunks::<4>().0.iter().map(|p| f32::from(p[0]) / 255.0).collect())
}

/// How a mask's alpha moved from `a` to `b`: the share of the frame it gained and lost, and the box around both.
fn alpha_moved(a: &[f32], b: &[f32], width: usize) -> Value {
    let n = a.len().max(1) as f64;
    let (mut added, mut removed) = (0usize, 0usize);
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
    for (i, (p, q)) in a.iter().zip(b).enumerate() {
        let d = q - p;
        if d.abs() < ALPHA_MOVED {
            continue;
        }
        if d > 0.0 {
            added += 1;
        } else {
            removed += 1;
        }
        let (x, y) = (i % width.max(1), i / width.max(1));
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
    }
    let height = (a.len() / width.max(1)).max(1) as f64;
    let w = width.max(1) as f64;
    let bbox = (x0 != usize::MAX).then(|| [x0 as f64 / w, y0 as f64 / height, x1 as f64 / w, y1 as f64 / height]);
    json!({"added_pct": look::round(added as f64 / n * 100.0, 2), "removed_pct": look::round(removed as f64 / n * 100.0, 2), "bbox": mask_inspect::bbox_json(bbox)})
}

/// The box around two masks' boxes.
fn union(a: Option<[f64; 4]>, b: Option<[f64; 4]>) -> Option<[f64; 4]> {
    match (a, b) {
        (Some(a), Some(b)) => Some([a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]),
        (one, None) | (None, one) => one,
    }
}

/// How a view of a mask looks where there is no mask: the photo for the overlays, black or white for the cut-outs.
fn unmasked(photo: &Shot, how: MaskInspectView) -> Shot {
    let rgba = photo
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let grey = (look::luma(p) * 255.0).round() as u8;
            match how {
                MaskInspectView::OnBlack | MaskInspectView::Matte => [0, 0, 0, 255],
                MaskInspectView::OnWhite => [255, 255, 255, 255],
                MaskInspectView::RubylithBw => [grey, grey, grey, 255],
                MaskInspectView::Rubylith | MaskInspectView::Contour => [p[0], p[1], p[2], 255],
            }
        })
        .collect();
    Shot { rgba, width: photo.width, height: photo.height }
}

/// The photo dimmed to grey with where the mask gained alpha in green and where it lost alpha in magenta.
fn alpha_heat(photo: &Shot, a: &[f32], b: &[f32]) -> Shot {
    let rgba = photo
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(a.iter().zip(b))
        .flat_map(|(p, (x, y))| {
            let base = look::luma(p) * 0.35;
            let d = f64::from(y - x);
            let (hue, strength) = if d >= f64::from(ALPHA_MOVED) {
                ([0.1, 1.0, 0.75], d)
            } else if d <= -f64::from(ALPHA_MOVED) {
                ([1.0, 0.1, 0.65], -d)
            } else {
                ([0.0; 3], 0.0)
            };
            let t = if strength > 0.0 { (0.35 + 0.65 * strength).min(1.0) } else { 0.0 };
            let [r, g, bl] = hue.map(|c| ((base * (1.0 - t) + c * t) * 255.0).round() as u8);
            [r, g, bl, 255]
        })
        .collect();
    Shot { rgba, width: photo.width, height: photo.height }
}

/// One state of a mask comparison: the edit, and whether mask `id` is in it.
struct Masked {
    settings: Value,
    film: Option<FilmSettings>,
    has: bool,
}

impl Masked {
    fn of(settings: Value, film: Option<FilmSettings>, id: u32) -> Result<Masked, String> {
        let has = mask_inspect::find_mask(&settings, id).is_ok();
        let settings = if has { mask_inspect::showing(&settings, id, None)? } else { settings };
        Ok(Masked { settings, film, has })
    }

    async fn matte(&self, held: &Held, driver: &Driver, cx: &mut AsyncApp, id: u32, framing: (u32, Option<[f64; 4]>)) -> Result<Option<Shot>, String> {
        match self.has {
            true => Ok(Some(mask_inspect::matte(held, driver, cx, &self.settings, id, framing).await?)),
            false => Ok(None),
        }
    }

    async fn view(&self, held: &Held, driver: &Driver, cx: &mut AsyncApp, drawn: Drawn) -> Result<Shot, String> {
        if self.has {
            return mask_inspect::view(held, driver, cx, (&self.settings, self.film.as_ref()), drawn).await;
        }
        let photo = look::render(held, driver, cx, drawn.edge, drawn.region, &Pick::Edit(&self.settings, self.film.as_ref()), true).await?;
        Ok(unmasked(&photo, drawn.how))
    }
}

/// `look compare` of one mask: a patch tried on the photo now (kept as a trial to look at again or make), or mask
/// `mask` between two saved states; its alpha moved, and given `channel` grade, what that does to the photo.
async fn compare_mask(hub: &Rc<Hub>, driver: &Driver, cx: &mut AsyncApp, p: Compare) -> Answer {
    if p.values.is_some() || p.curve.is_some() || p.detail.is_some() {
        return Err("compare tries values and a curve, or a mask patch, not both".into());
    }
    let (grade, alpha_wanted) = match p.channel.as_deref().unwrap_or("alpha") {
        "alpha" => (false, true),
        "grade" => (true, false),
        "both" => (true, true),
        other => return Err(format!("channel is alpha, grade or both, not {other}")),
    };
    let image = match p.image.as_deref().unwrap_or("none") {
        "none" => None,
        "pair" => Some(Picture::Pair),
        "heat" => Some(Picture::Heat),
        other => return Err(format!("a mask compare draws image pair, heat or none, not {other}")),
    };
    let how = p.overlay.as_deref().map(mask_inspect::inspect_view).transpose()?.unwrap_or(MaskInspectView::OnBlack);
    if image.is_none() && (p.overlay.is_some() || p.focus.is_some() || p.format.is_some() || p.region.is_some() || p.max_edge.is_some()) {
        return Err("overlay, focus, format, region and edge frame the picture; give image pair or heat".into());
    }
    if p.format.as_deref().is_some_and(|f| f != "png") {
        return Err("a mask compare's picture is a PNG, so its edges stay exact".into());
    }
    let held = hub.hold(driver, cx, p.photo.as_deref()).await?;
    let photo = held.id(driver, cx).ok_or(NO_PHOTO)?;
    let now = look::State::now(&held, driver, cx)?;
    let state = now.digest(&photo);
    let (base, candidate, id, trial) = match p.patch {
        Some(patch) => {
            if p.from.is_some() || p.to.is_some() {
                return Err("a patch is tried on the photo now; from and to compare saved states".into());
            }
            let (tried, plan) = mask_author::try_patch(&held, driver, cx, patch, &now).await?;
            let id = p.mask.unwrap_or(plan.mask_id);
            let candidate = Masked::of(tried.clone(), now.film.clone(), id)?;
            let handle = mask_author::keep(hub, &photo, &state, (tried, &plan), &now);
            (Masked::of(now.settings.clone(), now.film.clone(), id)?, candidate, id, Some(handle))
        }
        None => {
            let id = p.mask.ok_or("a mask compare takes args.mask, args.patch or both")?;
            let (from, from_film) = edit_at(&held, driver, cx, p.from.as_ref().unwrap_or(&json!("previous")))?;
            let (to, to_film) = edit_at(&held, driver, cx, p.to.as_ref().unwrap_or(&json!("current")))?;
            (Masked::of(from, from_film, id)?, Masked::of(to, to_film, id)?, id, None)
        }
    };
    if !base.has && !candidate.has {
        return Err(mask_inspect::find_mask(&now.settings, id).map_or_else(|e| format!("mask {id} is in neither state; {e}"), |_| format!("mask {id} is in neither state compared")));
    }
    if moved(&base.settings, &candidate.settings) {
        return Err("the two states frame the photo differently (crop, rotation or lens geometry), so their masks can't be laid over each other".into());
    }
    let a = base.matte(&held, driver, cx, id, (ANALYSIS, None)).await?;
    let b = candidate.matte(&held, driver, cx, id, (ANALYSIS, None)).await?;
    let (width, len) = a.as_ref().or(b.as_ref()).map(|s| (s.width as usize, s.rgba.len() / 4)).unwrap_or_default();
    let stats = [a.as_ref().map(mask_inspect::stats_of), b.as_ref().map(mask_inspect::stats_of)];
    let mut out = json!({"photo": photo, "state": state, "trial": trial, "id": id});
    if alpha_wanted {
        let mut moved = alpha_moved(&alpha(a.as_ref(), len), &alpha(b.as_ref(), len), width);
        moved["coverage_pct"] = json!(stats.map(|s| look::round(s.map_or(0.0, |s| s.coverage_pct), 2)));
        out["alpha"] = moved;
    }
    if grade {
        let was = look::render(&held, driver, cx, look::MEASURED, None, &Pick::Edit(&base.settings, base.film.as_ref()), true).await?;
        let now_shot = look::render(&held, driver, cx, look::MEASURED, None, &Pick::Edit(&candidate.settings, candidate.film.as_ref()), true).await?;
        out["grade"] = cx.background_spawn(async move { effect(&was, &now_shot, false) }).await;
    }
    let Some(image) = image else { return Ok(Output::json(strip(out))) };
    let facts = held.read(driver, cx, |e| e.facts.cloned()).flatten().ok_or(NO_PHOTO)?;
    let frame = look::frame_size(&facts, &candidate.settings, true)?;
    let region = mask_inspect::framed(p.region, p.focus.as_deref(), union(stats[0].and_then(|s| s.bbox), stats[1].and_then(|s| s.bbox)), frame)?;
    let (picture, framing) = match image {
        Picture::Pair => {
            let edge = p.max_edge.unwrap_or(PAIR_EDGE).clamp(64, 1024);
            let drawn = Drawn { id, how, edge, region };
            let (left, right) = (base.view(&held, driver, cx, drawn).await?, candidate.view(&held, driver, cx, drawn).await?);
            if (left.width, left.height) != (right.width, right.height) {
                return Err(format!("the renders came out {}x{} and {}x{}", left.width, left.height, right.width, right.height));
            }
            let framing = mask_inspect::placed(region, frame, &left);
            (pair(&left, &right), framing)
        }
        Picture::Heat | Picture::None => {
            let edge = p.max_edge.unwrap_or(HEAT_EDGE).clamp(64, 2048);
            let photo_shot = look::render(&held, driver, cx, edge, region, &Pick::Edit(&candidate.settings, candidate.film.as_ref()), true).await?;
            let (ma, mb) = (base.matte(&held, driver, cx, id, (edge, region)).await?, candidate.matte(&held, driver, cx, id, (edge, region)).await?);
            let len = photo_shot.rgba.len() / 4;
            let framing = mask_inspect::placed(region, frame, &photo_shot);
            (alpha_heat(&photo_shot, &alpha(ma.as_ref(), len), &alpha(mb.as_ref(), len)), framing)
        }
    };
    drop(held);
    mask_inspect::merge(&mut out, framing);
    out["overlay"] = json!(matches!(image, Picture::Pair).then(|| how.as_name()));
    let png = cx.background_spawn(async move { look::png(&picture) }).await?;
    Ok(Output::json(strip(out)).with_image(png))
}

pub async fn compare(hub: &Rc<Hub>, driver: &Driver, cx: &mut AsyncApp, value: Value) -> Answer {
    let p: Compare = args(value)?;
    if p.masked() {
        return compare_mask(hub, driver, cx, p).await;
    }
    if let Some(name) = p.mask_only() {
        return Err(format!("{name} is for comparing a mask; give args.mask or args.patch"));
    }
    let picture = picture(p.image.as_deref())?;
    let to_state = p.to.as_ref().map(state).transpose()?.unwrap_or(State::Current);
    let tries = p.values.is_some() || p.curve.is_some();
    let from_state = match &p.from {
        Some(v) => state(v)?,
        None if tries => to_state.clone(),
        None => State::Previous,
    };
    let held = hub.hold(driver, cx, p.photo.as_deref()).await?;
    let now = held.read(driver, cx, |e| Now::of(&e)).ok_or(NO_PHOTO)?;
    let facts = now.facts.clone().ok_or(NO_PHOTO)?;
    let from = side(from_state, &now, driver, cx)?;
    let to = side(to_state, &now, driver, cx)?;
    let (to, clamped) = match tries {
        true => tried(to, p.values.as_ref(), p.curve.as_ref(), &facts)?,
        false => (to, Vec::new()),
    };
    let cropped = [look::frame_size(&facts, &from.settings, true)?, look::frame_size(&facts, &to.settings, true)?];
    let crop = cropped[0] == cropped[1];
    if p.region.is_some() && moved(&from.settings, &to.settings) {
        return Err("the two states frame the photo differently (crop, rotation or lens geometry), so a region isn't the same place in both; compare without region, or a region of each with look preview".into());
    }
    if !crop {
        if p.region.is_some() {
            return Err(format!("the crops differ ({:?} against {:?}), so a region isn't the same place in both; compare without region", cropped[0], cropped[1]));
        }
        let whole = [look::frame_size(&facts, &from.settings, false)?, look::frame_size(&facts, &to.settings, false)?];
        if whole[0] != whole[1] {
            return Ok(Output::json(json!({"from": from.name, "to": to.name, "summary": "geometry changed, not comparable: the frames differ in shape even uncropped", "geometry_changed": true, "comparable": false, "frames": {"from": cropped[0], "to": cropped[1]}})));
        }
    }
    let edge = p.max_edge.unwrap_or(look::MEASURED).clamp(64, 2048);
    let a = look::render(&held, driver, cx, edge, p.region, &Pick::Edit(&from.settings, from.film.as_ref()), crop).await?;
    let b = look::render(&held, driver, cx, edge, p.region, &Pick::Edit(&to.settings, to.film.as_ref()), crop).await?;
    let traced = match curve::moved(&from.settings, &to.settings) {
        true => Some(look::input_frame(hub, &held, driver, cx, &look::State { settings: to.settings.clone(), film: to.film.clone() }, look::MEASURED).await?),
        false => None,
    };
    let curves = (from.settings["curve"].clone(), to.settings["curve"].clone());
    drop(held);
    if (a.width, a.height) != (b.width, b.height) {
        return Err(format!("the renders came out {}x{} and {}x{}", a.width, a.height, b.width, b.height));
    }
    let moved = moved(&from.settings, &to.settings);
    let detail = p.detail.unwrap_or(false);
    let lossless = p.region.is_some();
    let scale = match p.region {
        Some([x0, _, x1, _]) => Some(look::round((x1 - x0).abs() * look::frame_size(&facts, &to.settings, crop)?[0] / f64::from(b.width), 2)),
        None => None,
    };
    let (stats, image, block) = cx
        .background_spawn(async move {
            let block = traced.and_then(|input| curve::block(&curves.0, &curves.1, &curve::Intake::of(&input)).ok().flatten());
            let (stats, image) = diff(&a, &b, picture, moved, detail, lossless);
            (stats, image, block)
        })
        .await;
    let mut out = json!({"from": from.name, "to": to.name, "region": p.region, "scale": scale, "clamped": clamped});
    if !crop {
        out["frames"] = json!({"from": cropped[0], "to": cropped[1], "compared": "uncropped, since the crops differ"});
    }
    if let (Value::Object(out), Value::Object(stats)) = (&mut out, stats) {
        out.extend(stats);
    }
    if let Some(block) = block {
        out["curve"] = block;
    }
    let output = Output::json(strip(out));
    match image {
        Some(jpeg) => Ok(output.with_image(jpeg?)),
        None => Ok(output),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(width: u32, height: u32, paint: impl Fn(u32, u32) -> [u8; 3]) -> Shot {
        let rgba = (0..height).flat_map(|y| (0..width).map(move |x| (x, y))).flat_map(|(x, y)| {
            let [r, g, b] = paint(x, y);
            [r, g, b, 255]
        });
        Shot { rgba: rgba.collect(), width, height }
    }

    fn sorted_percentile(values: &[f64], q: f64) -> f64 {
        let mut sorted = values.to_vec();
        sorted.sort_unstable_by(f64::total_cmp);
        look::percentile(&sorted, q)
    }

    #[test]
    fn selected_percentiles_match_sorted_ones() {
        let values: Vec<f64> = (0..10_007u64).map(|i| ((i * 7919) % 10_007) as f64 / 97.0).collect();
        let qs = [0.0, 0.01, 0.05, 0.25, 0.5, 0.5, 0.75, 0.95, 0.99, 1.0];
        let got = look::percentiles(&mut values.clone(), qs);
        for (q, v) in qs.iter().zip(got) {
            assert_eq!(v, sorted_percentile(&values, *q), "q {q}");
        }
        assert_eq!(look::percentiles(&mut [], [0.5]), [0.0]);
    }

    #[test]
    fn a_diff_reads_the_same_numbers_as_sorting_every_pixel() {
        let (w, h) = (640, 427);
        let a = shot(w, h, |x, y| [(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
        let b = shot(w, h, |x, y| if x < w / 3 { [(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8] } else { [((x + 9) % 256) as u8, (y % 256) as u8, ((x + y + 30) % 256) as u8] });
        let d = Diff::of(&a, &b, false);
        let (pa, pb) = (a.rgba.as_chunks::<4>().0, b.rgba.as_chunks::<4>().0);
        let de: Vec<f64> = pa
            .iter()
            .zip(pb)
            .map(|(x, y)| {
                let (p, q) = (look::lab(x), look::lab(y));
                ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2)).sqrt()
            })
            .collect();
        let moved: Vec<f64> = de.iter().copied().filter(|d| *d >= CHANGED).collect();
        let n = de.len() as f64;
        let mean = de.iter().sum::<f64>() / n;
        assert!(!d.identical);
        assert_eq!(d.de, de);
        assert_eq!(d.detail["changed_px"], json!(moved.len()));
        assert_eq!(d.detail["dE"]["p50"], json!(look::round(sorted_percentile(&de, 0.5), 2)));
        assert_eq!(d.detail["dE"]["p95"], json!(look::round(sorted_percentile(&de, 0.95), 2)));
        assert_eq!(d.detail["dE"]["max"], json!(look::round(de.iter().copied().fold(0.0, f64::max), 2)));
        assert!((d.detail["dE"]["mean"].as_f64().unwrap_or(f64::NAN) - look::round(mean, 2)).abs() <= 0.011);
        assert_eq!(d.strength, sorted_percentile(&moved, 0.95));
        assert_eq!(d.scale, sorted_percentile(&de, 0.99).max(2.0 * CHANGED));
        let luma: Vec<f64> = pb.iter().map(look::luma).collect();
        for (name, q) in [("p1", 0.01), ("p5", 0.05), ("p50", 0.5), ("p95", 0.95), ("p99", 0.99)] {
            assert_eq!(d.now["luma"][name], json!(sorted_percentile(&luma, q)), "{name}");
        }
        assert_eq!(d.now, look::measure(&b));
        let same = Diff::of(&a, &a, false);
        assert!(same.identical);
        assert_eq!(same.summary, "identical");
    }
}
