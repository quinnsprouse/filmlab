use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{AppContext, Context, RenderImage};
use lightcraft_segment::MASK_SIDE;
use rayon::prelude::*;

use super::model::Pt;
use super::portrait::people_count;
use super::state::{Drag, Interaction, State};
use super::view::ViewSpace;
use crate::develop::Develop;
use crate::semantics::sam3::{self, JobOwner};
use crate::semantics::vision::VisionInstances;
use crate::ui::app::FilmlabApp;

const MATTE_EDGE: f64 = 1024.0;
const STROKE_EDGE: f64 = 2048.0;
const STROKE_TEXELS_PER_POINT: f64 = 2.0;
const WHOLE_FRAME_SLACK: f64 = 1e-4;
const KEY_STEPS: f64 = 1e5;
const RUBY: [u8; 3] = [255, 64, 64];
const FILL_OPACITY: f32 = 0.38;
const INSIDE: u8 = 127;
pub const DEADBAND: f64 = 6.0;
const BUSY_RETRY: Duration = Duration::from_millis(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HoverTarget {
    Person(usize),
    Instance(u8),
    Live(u64),
}

/// Maps overlay points to normalized image points; the engine's view geometry is affine.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ViewAffine {
    origin: Pt,
    across: Pt,
    down: Pt,
}

impl ViewAffine {
    pub fn of(space: &ViewSpace) -> Option<ViewAffine> {
        let mapped = space.to_image(&[Pt::new(0.0, 0.0), Pt::new(1.0, 0.0), Pt::new(0.0, 1.0)]);
        let [origin, x, y] = mapped.as_slice() else { return None };
        Some(ViewAffine { origin: *origin, across: Pt::new(x.x - origin.x, x.y - origin.y), down: Pt::new(y.x - origin.x, y.y - origin.y) })
    }

    pub fn apply(&self, at: Pt) -> Pt {
        Pt::new(self.origin.x + at.x * self.across.x + at.y * self.down.x, self.origin.y + at.x * self.across.y + at.y * self.down.y)
    }

    fn over_frame(&self, frame: (f64, f64)) -> ViewAffine {
        ViewAffine { origin: self.origin, across: Pt::new(self.across.x * frame.0, self.across.y * frame.0), down: Pt::new(self.down.x * frame.1, self.down.y * frame.1) }
    }

    fn is_identity(&self) -> bool {
        let near = |a: f64, b: f64| (a - b).abs() < WHOLE_FRAME_SLACK;
        near(self.origin.x, 0.0) && near(self.origin.y, 0.0) && near(self.across.x, 1.0) && near(self.across.y, 0.0) && near(self.down.x, 0.0) && near(self.down.y, 1.0)
    }

    fn quantized(&self) -> [i64; 6] {
        [self.origin.x, self.origin.y, self.across.x, self.across.y, self.down.x, self.down.y].map(|v| (v * KEY_STEPS).round() as i64)
    }
}

/// What the viewer shades over the photo: a hover target's coverage, framed the same at every zoom and pan, or the
/// brush stroke being painted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewerKey {
    Target { photo_gen: u64, target: HoverTarget, framing: [i64; 6] },
    Stroke { serial: u64, stamped: usize },
}

/// A coverage plane spanning the whole frame, one byte a texel, for `Viewer::set_hover_mask`.
pub struct ViewerMask<'a> {
    pub key: ViewerKey,
    pub width: u32,
    pub height: u32,
    pub coverage: &'a [u8],
}

struct Plane {
    width: usize,
    height: usize,
    coverage: Arc<Vec<u8>>,
}

struct StrokeCanvas {
    serial: u64,
    frame: (f64, f64),
    size: (usize, usize),
    radius: f64,
    solid: f64,
    coverage: Vec<u8>,
    stamped: usize,
}

impl StrokeCanvas {
    fn new(serial: u64, frame: (f64, f64), radius_points: f64, feather: f64) -> StrokeCanvas {
        let texels = (frame.0.max(frame.1) * STROKE_TEXELS_PER_POINT).clamp(1.0, STROKE_EDGE);
        let scale = texels / frame.0.max(frame.1).max(1.0);
        let size = ((frame.0 * scale).round().max(1.0) as usize, (frame.1 * scale).round().max(1.0) as usize);
        let radius = (radius_points * scale).max(0.5);
        let solid = radius * (1.0 - feather / 100.0).max(0.05);
        StrokeCanvas { serial, frame, size, radius, solid, coverage: vec![0; size.0 * size.1], stamped: 0 }
    }

    fn fits(&self, frame: (f64, f64), radius_points: f64, feather: f64, points: usize) -> bool {
        let fresh = StrokeCanvas::new(self.serial, frame, radius_points, feather);
        self.frame == frame && self.size == fresh.size && self.radius == fresh.radius && self.solid == fresh.solid && self.stamped <= points
    }

    fn stamp_from(&mut self, points: &[Pt]) {
        let scale = self.size.0 as f64 / self.frame.0.max(1.0);
        let texel = |p: Pt| Pt::new(p.x * scale, p.y * scale);
        for at in self.stamped..points.len() {
            let to = texel(points[at]);
            let from = at.checked_sub(1).map_or(to, |before| texel(points[before]));
            self.stamp(from, to);
        }
        self.stamped = points.len();
    }

    fn stamp(&mut self, from: Pt, to: Pt) {
        let (w, h) = self.size;
        let (radius, solid) = (self.radius, self.solid);
        let span = |a: f64, b: f64, limit: usize| ((a.min(b) - radius).floor().max(0.0) as usize, ((a.max(b) + radius).ceil().max(0.0) as usize).min(limit));
        let ((x0, x1), (y0, y1)) = (span(from.x, to.x, w), span(from.y, to.y, h));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.coverage[y0 * w..y1 * w].par_chunks_mut(w).enumerate().for_each(|(row, line)| {
            let y = (y0 + row) as f64 + 0.5;
            for (x, cell) in line.iter_mut().enumerate().take(x1).skip(x0) {
                let reach = distance_to_segment(Pt::new(x as f64 + 0.5, y), from, to);
                if reach < radius {
                    let strength = if reach <= solid { 1.0 } else { (radius - reach) / (radius - solid).max(f64::EPSILON) };
                    *cell = (*cell).max((strength * 255.0).round() as u8);
                }
            }
        });
    }
}

fn distance_to_segment(p: Pt, a: Pt, b: Pt) -> f64 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length = dx * dx + dy * dy;
    let t = if length <= f64::EPSILON { 0.0 } else { (((p.x - a.x) * dx + (p.y - a.y) * dy) / length).clamp(0.0, 1.0) };
    (p.x - (a.x + t * dx)).hypot(p.y - (a.y + t * dy))
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct HoverMatteKey {
    pub photo_gen: u64,
    pub target: HoverTarget,
    pub raster: (usize, usize),
    pub frame: (f64, f64),
    pub view: ViewAffine,
}

type Lookup = (u64, bool, usize);

#[derive(Clone)]
pub struct LiveMask {
    pub photo_key: String,
    pub photo_gen: u64,
    pub norm: Pt,
    pub mask: Arc<Vec<u8>>,
    stamp: u64,
}

impl LiveMask {
    fn covers(&self, norm: Pt) -> bool {
        let cell = |v: f64| ((v * MASK_SIDE as f64) as usize).min(MASK_SIDE - 1);
        (0.0..=1.0).contains(&norm.x) && (0.0..=1.0).contains(&norm.y) && self.mask.get(cell(norm.y) * MASK_SIDE + cell(norm.x)).is_some_and(|a| *a > INSIDE)
    }
}

#[derive(Default)]
struct Probe {
    seq: u64,
    in_flight: bool,
    moved: bool,
    sent_at: Option<Pt>,
}

#[derive(Default)]
pub struct Hover {
    pub pill: Option<usize>,
    pub photo: Option<HoverTarget>,
    pub view: Option<ViewAffine>,
    pub pointer: Option<Pt>,
    pub live: Option<LiveMask>,
    pub on_viewer: bool,
    probe: Probe,
    source: Option<(Lookup, Option<Arc<VisionInstances>>)>,
    matte: Option<(HoverMatteKey, Option<Arc<RenderImage>>)>,
    frame: Option<(f64, f64)>,
    plane: Option<(ViewerKey, Option<Plane>)>,
    stroke: Option<StrokeCanvas>,
    strokes: u64,
}

impl Hover {
    pub fn forget_targets(&mut self) {
        self.pill = None;
        self.photo = None;
        self.view = None;
        self.source = None;
        self.pointer = None;
        self.live = None;
        self.probe = Probe { seq: self.probe.seq.wrapping_add(1), ..Probe::default() };
    }

    pub fn shown(&self) -> Option<Arc<RenderImage>> {
        self.matte.as_ref().and_then(|(_, image)| image.clone())
    }

    pub fn wanted(&self, interaction: Interaction, dragging: bool, photo_gen: u64) -> Option<HoverTarget> {
        let objects = matches!(interaction, Interaction::Object(_)) && !dragging;
        let live = self
            .live
            .as_ref()
            .zip(self.pointer)
            .filter(|(live, at)| objects && live.photo_gen == photo_gen && (self.probe.in_flight || live.covers(*at)))
            .map(|(live, _)| HoverTarget::Live(live.stamp));
        let photo = self.photo.filter(|_| objects);
        self.pill.map(HoverTarget::Person).or(live).or(photo)
    }

    pub fn primed_at(&self, at: Pt, space: &ViewSpace, photo_gen: u64) -> Option<LiveMask> {
        let live = self.live.as_ref().filter(|live| live.photo_gen == photo_gen)?;
        let shown_at = *space.to_view(&[live.norm]).first()?;
        ((shown_at.x - at.x).hypot(shown_at.y - at.y) < DEADBAND).then(|| live.clone())
    }
}

struct Probed {
    seq: u64,
    photo_key: String,
    photo_gen: u64,
    norm: Pt,
    found: Result<sam3::Hover, String>,
}

pub fn probe(app: &mut FilmlabApp, at: Pt, cx: &mut Context<FilmlabApp>) {
    let state = &mut app.tools.masks;
    let Some(norm) = state.hover.view.map(|view| view.apply(at)) else { return };
    if !matches!(state.interaction, Interaction::Object(_)) || state.pointer.drag.is_some() || !(0.0..=1.0).contains(&norm.x) || !(0.0..=1.0).contains(&norm.y) {
        return;
    }
    let probe = &mut state.hover.probe;
    if probe.in_flight {
        probe.moved = true;
        return;
    }
    if probe.sent_at.is_some_and(|sent| (sent.x - at.x).hypot(sent.y - at.y) < DEADBAND) {
        return;
    }
    let Some(ctx) = app.develop.read(cx).sam3_context() else { return };
    let hover = &mut app.tools.masks.hover;
    if hover.live.as_ref().is_some_and(|live| live.photo_key != ctx.encoded_key || live.photo_gen != ctx.photo_gen) {
        hover.live = None;
    }
    if !sam3::is_encoded_for(&ctx.encoded_key) {
        return;
    }
    let probe = &mut hover.probe;
    probe.seq = probe.seq.wrapping_add(1);
    probe.in_flight = true;
    probe.moved = false;
    probe.sent_at = Some(at);
    let (seq, photo_key, photo_gen) = (probe.seq, ctx.encoded_key, ctx.photo_gen);
    cx.spawn(async move |this, cx| {
        let asked = photo_key.clone();
        let found = cx
            .background_spawn(async move { sam3::hover(&asked, [norm.x as f32, norm.y as f32], JobOwner::UiInteractive(photo_gen)) })
            .await;
        let _ = this.update(cx, |app, cx| settle(app, Probed { seq, photo_key, photo_gen, norm, found }, cx));
    })
    .detach();
}

fn settle(app: &mut FilmlabApp, probed: Probed, cx: &mut Context<FilmlabApp>) {
    let hover = &mut app.tools.masks.hover;
    if hover.probe.seq != probed.seq {
        return;
    }
    hover.probe.in_flight = false;
    let busy = match probed.found {
        Ok(sam3::Hover::Mask(mask)) => {
            let Probed { seq: stamp, photo_key, photo_gen, norm, .. } = probed;
            hover.live = Some(LiveMask { photo_key, photo_gen, norm, mask: Arc::new(mask), stamp });
            false
        }
        Ok(sam3::Hover::Busy) => {
            hover.probe.sent_at = None;
            true
        }
        Ok(sam3::Hover::Cold) | Err(_) => {
            hover.live = None;
            false
        }
    };
    let moved = std::mem::take(&mut hover.probe.moved);
    if !app.sync_viewer_mask(cx, true) {
        cx.notify();
    }
    if busy {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BUSY_RETRY).await;
            let _ = this.update(cx, reprobe);
        })
        .detach();
    } else if moved {
        reprobe(app, cx);
    }
}

fn reprobe(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    if let Some(at) = app.tools.masks.pointer.cursor {
        probe(app, at, cx);
    }
}

pub fn instances(state: &mut State, d: &Develop) -> Option<Arc<VisionInstances>> {
    let lookup = (d.photo_gen(), d.current_semantics().is_some(), people_count(state, d.photo_id.as_ref()));
    if let Some((seen, found)) = &state.hover.source
        && *seen == lookup
    {
        return found.clone();
    }
    let found = d.sam3_context().and_then(|ctx| crate::semantics::vision::cached_instances(&ctx.path));
    state.hover.source = Some((lookup, found.clone()));
    found
}

pub fn target_at(instances: &VisionInstances, norm: Pt) -> Option<HoverTarget> {
    let (u, v) = (norm.x as f32, norm.y as f32);
    if let Some(found) = instances.person_at(u, v) {
        return instances.person_instances.iter().position(|p| std::ptr::eq(p, found)).map(HoverTarget::Person);
    }
    match instances.fg_instance_at(u, v) {
        0 => None,
        id => Some(HoverTarget::Instance(id)),
    }
}

enum Coverage<'a> {
    Alpha(&'a [u8]),
    Instance(&'a [u8], u8),
}

impl Coverage<'_> {
    fn of(instances: &VisionInstances, target: HoverTarget) -> Option<Coverage<'_>> {
        let size = instances.width * instances.height;
        let coverage = match target {
            HoverTarget::Person(index) => Coverage::Alpha(&instances.person_instances.get(index)?.alpha),
            HoverTarget::Instance(id) => Coverage::Instance(&instances.fg_instance_ids, id),
            HoverTarget::Live(_) => return None,
        };
        let plane = match &coverage {
            Coverage::Alpha(plane) | Coverage::Instance(plane, _) => plane,
        };
        (size > 0 && plane.len() == size).then_some(coverage)
    }

    fn at(&self, i: usize) -> f32 {
        match self {
            Coverage::Alpha(plane) => f32::from(plane[i]),
            Coverage::Instance(ids, id) => {
                if ids[i] == *id {
                    255.0
                } else {
                    0.0
                }
            }
        }
    }
}

struct Source<'a> {
    coverage: Coverage<'a>,
    width: usize,
    height: usize,
}

impl Source<'_> {
    fn sample(&self, norm: Pt) -> u8 {
        if !(0.0..=1.0).contains(&norm.x) || !(0.0..=1.0).contains(&norm.y) {
            return 0;
        }
        let (w, h) = (self.width, self.height);
        let x = (norm.x * w as f64 - 0.5).clamp(0.0, (w - 1) as f64);
        let y = (norm.y * h as f64 - 0.5).clamp(0.0, (h - 1) as f64);
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
        let (fx, fy) = ((x - x0 as f64) as f32, (y - y0 as f64) as f32);
        let row = |y: usize| {
            let (a, b) = (self.coverage.at(y * w + x0), self.coverage.at(y * w + x1));
            a + (b - a) * fx
        };
        let (top, bottom) = (row(y0), row(y1));
        (top + (bottom - top) * fy).round() as u8
    }
}

pub fn raster_size(frame: (f64, f64)) -> (usize, usize) {
    let scale = (MATTE_EDGE / frame.0.max(frame.1).max(1.0)).min(1.0);
    ((frame.0 * scale).round().max(1.0) as usize, (frame.1 * scale).round().max(1.0) as usize)
}

fn coverage_raster(source: &Source, view: &ViewAffine, frame: (f64, f64), raster: (usize, usize)) -> Vec<u8> {
    let (w, h) = raster;
    let (sx, sy) = (frame.0 / w as f64, frame.1 / h as f64);
    let mut out = vec![0u8; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let vy = (y as f64 + 0.5) * sy;
        for (x, cell) in row.iter_mut().enumerate() {
            *cell = source.sample(view.apply(Pt::new((x as f64 + 0.5) * sx, vy)));
        }
    });
    out
}

/// Straight-alpha RGBA: a translucent rubylith fill with a solid one-pixel contour; `None` when nothing is covered.
pub fn rubylith(coverage: &[u8], raster: (usize, usize)) -> Option<Vec<u8>> {
    let (w, h) = raster;
    if coverage.len() != w * h || coverage.iter().all(|a| *a == 0) {
        return None;
    }
    let inside = |x: usize, y: usize| coverage[y * w + x] > INSIDE;
    let mut rgba = vec![0u8; w * h * 4];
    rgba.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let a = coverage[y * w + x];
            let edge = inside(x, y)
                && ((x > 0 && !inside(x - 1, y)) || (x + 1 < w && !inside(x + 1, y)) || (y > 0 && !inside(x, y - 1)) || (y + 1 < h && !inside(x, y + 1)));
            let alpha = if edge { 255 } else { (f32::from(a) * FILL_OPACITY).round() as u8 };
            *px = [RUBY[0], RUBY[1], RUBY[2], alpha];
        }
    });
    Some(rgba)
}

fn build(source: &Source, key: &HoverMatteKey) -> Option<Arc<RenderImage>> {
    let coverage = coverage_raster(source, &key.view, key.frame, key.raster);
    let rgba = rubylith(&coverage, key.raster)?;
    crate::pictures::image_of(key.raster.0 as u32, key.raster.1 as u32, rgba)
}

fn build_matte(state: &mut State, d: &Develop, key: &HoverMatteKey) -> Option<Option<Arc<RenderImage>>> {
    if let HoverTarget::Live(_) = key.target {
        let live = state.hover.live.as_ref()?;
        return Some(build(&Source { coverage: Coverage::Alpha(&live.mask), width: MASK_SIDE, height: MASK_SIDE }, key));
    }
    let found = instances(state, d)?;
    let coverage = Coverage::of(&found, key.target);
    Some(coverage.and_then(|coverage| build(&Source { coverage, width: found.width, height: found.height }, key)))
}

/// Brings the hover matte up to date for this frame, rebuilding it only when its key changes, and hands back the
/// image it replaced so the caller can free its atlas tile.
pub fn refresh(state: &mut State, d: &Develop, frame: (f64, f64)) -> Option<Arc<RenderImage>> {
    state.hover.frame = Some(frame);
    let wanted = state.hover.wanted(state.interaction, state.pointer.drag.is_some(), d.photo_gen()).filter(|_| !state.hover.on_viewer);
    let key = match (wanted, state.hover.view) {
        (Some(target), Some(view)) => Some(HoverMatteKey { photo_gen: d.photo_gen(), target, raster: raster_size(frame), frame, view }),
        _ => None,
    };
    if state.hover.matte.as_ref().map(|(seen, _)| seen) == key.as_ref() {
        return None;
    }
    let stale = state.hover.matte.take().and_then(|(_, image)| image);
    if let Some(key) = key
        && let Some(image) = build_matte(state, d, &key)
    {
        state.hover.matte = Some((key, image));
    }
    stale
}

/// Hands hover mattes and brush strokes to the viewer's shader while `on`, leaving GPUI none to draw; off, they
/// go back to GPUI images and the viewer's planes are let go.
pub fn show_on_viewer(state: &mut State, on: bool) {
    state.hover.on_viewer = on;
    if !on {
        state.hover.plane = None;
        state.hover.stroke = None;
    }
}

/// The coverage the viewer should shade now: the stroke being painted, else the hovered object's matte.
pub fn viewer_mask<'a>(state: &'a mut State, d: &Develop) -> Option<ViewerMask<'a>> {
    if !state.hover.on_viewer {
        return None;
    }
    if let Some(Drag::Paint { points }) = &state.pointer.drag {
        return stroke_mask(&mut state.hover, points, state.brush.size, state.brush.feather);
    }
    state.hover.stroke = None;
    let target = state.hover.wanted(state.interaction, state.pointer.drag.is_some(), d.photo_gen())?;
    let framing = state.hover.view?.over_frame(state.hover.frame?);
    let key = ViewerKey::Target { photo_gen: d.photo_gen(), target, framing: framing.quantized() };
    if state.hover.plane.as_ref().map(|(seen, _)| *seen) != Some(key) {
        let plane = target_plane(state, d, target, &framing)?;
        state.hover.plane = Some((key, plane));
    }
    let plane = state.hover.plane.as_ref().and_then(|(_, plane)| plane.as_ref())?;
    Some(ViewerMask { key, width: plane.width as u32, height: plane.height as u32, coverage: &plane.coverage })
}

fn stroke_mask<'a>(hover: &'a mut Hover, points: &[Pt], size: f64, feather: f64) -> Option<ViewerMask<'a>> {
    let frame = hover.frame?;
    let radius_points = size * frame.0.max(frame.1);
    if !hover.stroke.as_ref().is_some_and(|canvas| canvas.fits(frame, radius_points, feather, points.len())) {
        hover.strokes = hover.strokes.wrapping_add(1);
        hover.stroke = Some(StrokeCanvas::new(hover.strokes, frame, radius_points, feather));
    }
    let canvas = hover.stroke.as_mut()?;
    canvas.stamp_from(points);
    let key = ViewerKey::Stroke { serial: canvas.serial, stamped: canvas.stamped };
    Some(ViewerMask { key, width: canvas.size.0 as u32, height: canvas.size.1 as u32, coverage: &canvas.coverage })
}

fn target_plane(state: &mut State, d: &Develop, target: HoverTarget, framing: &ViewAffine) -> Option<Option<Plane>> {
    let frame = state.hover.frame?;
    if let HoverTarget::Live(_) = target {
        let live = state.hover.live.as_ref()?;
        if framing.is_identity() {
            let covered = live.mask.iter().any(|a| *a > 0);
            return Some(covered.then(|| Plane { width: MASK_SIDE, height: MASK_SIDE, coverage: live.mask.clone() }));
        }
        return Some(framed_plane(&Source { coverage: Coverage::Alpha(&live.mask), width: MASK_SIDE, height: MASK_SIDE }, framing, frame));
    }
    let found = instances(state, d)?;
    let Some(coverage) = Coverage::of(&found, target) else { return Some(None) };
    let source = Source { coverage, width: found.width, height: found.height };
    Some(if framing.is_identity() { whole_plane(&source) } else { framed_plane(&source, framing, frame) })
}

fn whole_plane(source: &Source) -> Option<Plane> {
    let coverage: Vec<u8> = (0..source.width * source.height).map(|i| source.coverage.at(i) as u8).collect();
    coverage.iter().any(|a| *a > 0).then(|| Plane { width: source.width, height: source.height, coverage: Arc::new(coverage) })
}

fn framed_plane(source: &Source, framing: &ViewAffine, frame: (f64, f64)) -> Option<Plane> {
    let to_edge = MATTE_EDGE / frame.0.max(frame.1).max(f64::EPSILON);
    let (width, height) = raster_size((frame.0 * to_edge, frame.1 * to_edge));
    let coverage = coverage_raster(source, framing, (1.0, 1.0), (width, height));
    coverage.iter().any(|a| *a > 0).then(|| Plane { width, height, coverage: Arc::new(coverage) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rubylith_fills_translucent_and_outlines_one_pixel() {
        let (w, h) = (6, 5);
        let mut coverage = vec![0u8; w * h];
        for y in 1..4 {
            for x in 1..5 {
                coverage[y * w + x] = 255;
            }
        }
        let rgba = rubylith(&coverage, (w, h)).expect("covered");
        let alpha = |x: usize, y: usize| rgba[(y * w + x) * 4 + 3];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(1, 1), 255);
        assert_eq!(alpha(4, 3), 255);
        assert_eq!(alpha(2, 2), (255.0 * FILL_OPACITY).round() as u8);
        assert_eq!(&rgba[(2 * w + 2) * 4..(2 * w + 2) * 4 + 3], &RUBY);
    }

    #[test]
    fn rubylith_is_none_when_nothing_is_covered() {
        assert!(rubylith(&[0; 12], (4, 3)).is_none());
        assert!(rubylith(&[255; 5], (4, 3)).is_none());
    }

    #[test]
    fn targets_resolve_people_before_instances() {
        let (w, h) = (4, 2);
        let mut alpha = vec![0u8; w * h];
        alpha[0] = 255;
        let person = crate::semantics::vision::PersonInstance { index: 0, box_norm: [0.0, 0.0, 0.25, 0.5], alpha, face_indices: Vec::new() };
        let instances = VisionInstances { width: w, height: h, person_instances: vec![person], fg_instance_ids: vec![1, 1, 2, 0, 0, 0, 0, 0], face_features: Vec::new() };
        assert_eq!(target_at(&instances, Pt::new(0.1, 0.2)), Some(HoverTarget::Person(0)));
        assert_eq!(target_at(&instances, Pt::new(0.6, 0.2)), Some(HoverTarget::Instance(2)));
        assert_eq!(target_at(&instances, Pt::new(0.9, 0.9)), None);
    }

    #[test]
    fn sampling_follows_the_view_affine() {
        let ids = [0u8, 3, 0, 0];
        let source = Source { coverage: Coverage::Instance(&ids, 3), width: 2, height: 2 };
        let view = ViewAffine { origin: Pt::new(0.0, 0.0), across: Pt::new(0.01, 0.0), down: Pt::new(0.0, 0.01) };
        let coverage = coverage_raster(&source, &view, (100.0, 100.0), (2, 2));
        assert_eq!(coverage, vec![0, 255, 0, 0]);
    }

    #[test]
    fn a_brush_stroke_stamps_a_solid_core_a_feathered_edge_and_nothing_past_its_radius() {
        let mut canvas = StrokeCanvas::new(1, (100.0, 50.0), 10.0, 50.0);
        assert_eq!((canvas.size, canvas.radius, canvas.solid), ((200, 100), 20.0, 10.0));
        canvas.stamp_from(&[Pt::new(20.0, 25.0), Pt::new(80.0, 25.0)]);
        let at = |x: usize, y: usize| canvas.coverage[y * 200 + x];
        assert_eq!(at(100, 50), 255);
        assert_eq!(at(100, 50 - 9), 255);
        assert!((100..160).contains(&at(100, 50 - 15)));
        assert_eq!(at(100, 50 - 21), 0);
        assert_eq!(at(10, 50), 0);
        assert_eq!(canvas.stamped, 2);
    }

    #[test]
    fn raster_caps_the_long_edge() {
        assert_eq!(raster_size((2048.0, 1024.0)), (1024, 512));
        assert_eq!(raster_size((300.0, 200.0)), (300, 200));
    }

    #[test]
    fn photo_hover_shows_only_in_object_mode_without_a_drag() {
        let hover = Hover { photo: Some(HoverTarget::Instance(4)), ..Hover::default() };
        assert_eq!(hover.wanted(Interaction::Object(None), false, 1), Some(HoverTarget::Instance(4)));
        assert_eq!(hover.wanted(Interaction::Object(None), true, 1), None);
        assert_eq!(hover.wanted(Interaction::Adjust, false, 1), None);
        let pill = Hover { pill: Some(1), ..hover };
        assert_eq!(pill.wanted(Interaction::Adjust, false, 1), Some(HoverTarget::Person(1)));
    }

    #[test]
    fn a_live_sam_mask_shows_over_its_object_or_while_the_next_is_coming_and_never_on_another_photo() {
        let mut mask = vec![0u8; MASK_SIDE * MASK_SIDE];
        mask[..MASK_SIDE * MASK_SIDE / 2].fill(255);
        let live = LiveMask { photo_key: "a".into(), photo_gen: 1, norm: Pt::new(0.5, 0.25), mask: Arc::new(mask), stamp: 9 };
        let mut hover = Hover { photo: Some(HoverTarget::Instance(4)), live: Some(live), pointer: Some(Pt::new(0.5, 0.25)), ..Hover::default() };
        let object = Interaction::Object(None);
        assert_eq!(hover.wanted(object, false, 1), Some(HoverTarget::Live(9)));
        assert_eq!(hover.wanted(object, false, 2), Some(HoverTarget::Instance(4)));
        hover.pointer = Some(Pt::new(0.5, 0.75));
        assert_eq!(hover.wanted(object, false, 1), Some(HoverTarget::Instance(4)));
        hover.probe.in_flight = true;
        assert_eq!(hover.wanted(object, false, 1), Some(HoverTarget::Live(9)));
        hover.forget_targets();
        assert_eq!(hover.wanted(object, false, 1), None);
        assert!(!hover.probe.in_flight);
    }
}
