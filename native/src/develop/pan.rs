use std::sync::Arc;

use gpui_kit::{AppContext, Context};
use rayon::prelude::*;
use serde_json::json;

use super::plans::{Layer, Plan, plans, same_look, visible_region};
use super::{Develop, DisplayFrame, Running, Wish};
use crate::camera::{Region, camera_of};

/// How far past the visible edge the detail frame reaches before a strip is rendered there.
const LEAD: usize = 128;
/// How wide a strip is: narrow enough to render between a few frames of a pan.
const STRIP: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Rect {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

impl Rect {
    fn of(plan: &Plan) -> Option<Rect> {
        let w = plan.view["window"].as_array()?;
        let at = |k: usize| w.get(k).and_then(serde_json::Value::as_u64).map(|v| v as usize);
        Some(Rect { x: at(0)?, y: at(1)?, w: at(2)?, h: at(3)? })
    }

    fn right(self) -> usize {
        self.x + self.w
    }

    fn bottom(self) -> usize {
        self.y + self.h
    }

    fn union(self, other: Rect) -> Rect {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Rect { x, y, w: self.right().max(other.right()) - x, h: self.bottom().max(other.bottom()) - y }
    }

    fn region(self, (fw, fh): (usize, usize)) -> Region {
        let (fw, fh) = (fw as f64, fh as f64);
        Region { u0: self.x as f64 / fw, v0: self.y as f64 / fh, u1: self.right() as f64 / fw, v1: self.bottom() as f64 / fh }
    }
}

fn full_of(plan: &Plan) -> Option<(usize, usize)> {
    Some((plan.view["maxW"].as_u64()? as usize, plan.view["maxH"].as_u64()? as usize))
}

/// Trims `span` (on one axis) to at most `most` long, keeping `keep` inside it and cutting from the side `keep` is
/// farther from.
fn trim(start: usize, len: usize, keep: (usize, usize), most: usize) -> (usize, usize) {
    if len <= most {
        return (start, len);
    }
    let cut = len - most;
    let before = keep.0.saturating_sub(start);
    let after = (start + len).saturating_sub(keep.1);
    if before >= after { (start + cut.min(before), most) } else { (start, most) }
}

enum Ahead {
    Covered,
    Strip(Rect, Rect),
    Lost,
}

/// The next strip beyond the shown window toward where the view is heading, and the window the shown one becomes
/// with it joined on (no wider than the view plus a strip and its lead on each side).
fn ahead(shown: Rect, full: (usize, usize), visible: Region) -> Ahead {
    let (fw, fh) = full;
    let px = |u: f64, n: usize| (u * n as f64).round() as usize;
    let (vx0, vx1, vy0, vy1) = (px(visible.u0, fw), px(visible.u1, fw), px(visible.v0, fh), px(visible.v1, fh));
    let short = |want: usize, have: usize| want.saturating_sub(have);
    let needs = [
        (short((vx1 + LEAD).min(fw), shown.right()), Rect { x: shown.right(), y: shown.y, w: STRIP.min(fw - shown.right()), h: shown.h }),
        (short(shown.x, vx0.saturating_sub(LEAD)), Rect { x: shown.x.saturating_sub(STRIP), y: shown.y, w: shown.x.min(STRIP), h: shown.h }),
        (short((vy1 + LEAD).min(fh), shown.bottom()), Rect { x: shown.x, y: shown.bottom(), w: shown.w, h: STRIP.min(fh - shown.bottom()) }),
        (short(shown.y, vy0.saturating_sub(LEAD)), Rect { x: shown.x, y: shown.y.saturating_sub(STRIP), w: shown.w, h: shown.y.min(STRIP) }),
    ];
    let Some((need, strip)) = needs.into_iter().filter(|(need, s)| *need > 0 && s.w > 0 && s.h > 0).max_by_key(|(need, _)| *need) else { return Ahead::Covered };
    if need > LEAD + STRIP {
        return Ahead::Lost;
    }
    let joined = shown.union(strip);
    let reach = LEAD + STRIP;
    let (x, w) = trim(joined.x, joined.w, (vx0, vx1), vx1 - vx0 + 2 * reach);
    let (y, h) = trim(joined.y, joined.h, (vy0, vy1), vy1 - vy0 + 2 * reach);
    Ahead::Strip(strip, Rect { x, y, w, h })
}

fn blit(into: &mut [u8], to: Rect, from: &[u8], at: Rect) {
    let x0 = to.x.max(at.x);
    let x1 = to.right().min(at.right());
    if x1 <= x0 {
        return;
    }
    let bytes = (x1 - x0) * 4;
    into.par_chunks_mut(to.w * 4).enumerate().for_each(|(j, row)| {
        let y = to.y + j;
        if y < at.y || y >= at.bottom() {
            return;
        }
        let src = ((y - at.y) * at.w + (x0 - at.x)) * 4;
        let dst = (x0 - to.x) * 4;
        row[dst..dst + bytes].copy_from_slice(&from[src..src + bytes]);
    });
}

fn joined(old: &DisplayFrame, was: Rect, strip: &[u8], at: Rect, to: Rect, full: (usize, usize)) -> DisplayFrame {
    let mut rgba = vec![0u8; to.w * to.h * 4];
    blit(&mut rgba, to, old.rgba_bytes(), was);
    blit(&mut rgba, to, strip, at);
    DisplayFrame { id: super::next_frame_id(), width: to.w as u32, height: to.h as u32, rgba, gpu: None, region: to.region(full), histogram: old.histogram.clone() }
}

/// A shown detail frame made of strips joined on while panning: it looks right but isn't one render of its window,
/// so once the pan settles that window is rendered whole.
pub fn pieced(plan: &Plan) -> bool {
    plan.view.get("pieced").is_some()
}

/// A strip to render and what it joins: the detail plan and frame on screen (`was` in the photo's pixels at the
/// zoom) and the window they become (`to`).
struct Strip {
    plan: Plan,
    base: Plan,
    frame: Arc<DisplayFrame>,
    was: Rect,
    at: Rect,
    to: Rect,
    full: (usize, usize),
}

impl Develop {
    // why: a pan moves the detail frame already on screen; only the edge it uncovers is new, so while the pan goes on a
    // strip is rendered there and joined on, instead of the whole window once the hand stops. A gesture no strip can
    // follow (a pinch to another scale, or a pan past the shown window) is false: its window is rendered whole at once
    pub(super) fn pan_ahead(&mut self, cx: &mut Context<Develop>) -> bool {
        let Strip { plan, base, frame, was, at: strip, to, full } = match self.strip() {
            Some(Ok(strip)) => strip,
            Some(Err(Ahead::Covered)) => return true,
            _ => return false,
        };
        let wish = Wish::new();
        let engine = self.engine.clone();
        let wanted = wish.wanted();
        let key = super::source_key(&plan.photo_id, plan.level);
        let mut view = plan.view.clone();
        if let Some(o) = &plan.overlay {
            view["overlay"] = o.clone();
        }
        if let Some(f) = &plan.film {
            view["film"] = f.to_value();
        }
        view["zeroCopy"] = json!(true);
        let settings = plan.settings.clone();
        let film = plan.film.clone();
        self.running = Some(Running { plan, curve_input: false, wish });
        cx.spawn(async move |this, cx| {
            let made = cx
                .background_spawn(async move {
                    let rendered = engine
                        .with(|engine| {
                            crate::library::ensure_luts(engine, film.as_ref())?;
                            crate::perf::interactive(|| engine.render_develop_while(&key, &settings, &view.to_string(), Some(wanted)))
                        })
                        .ok()?
                        .ok()??;
                    if (rendered.width as usize, rendered.height as usize) != (strip.w, strip.h) {
                        return None;
                    }
                    let mut rendered = rendered;
                    let strip_gpu = rendered.take_gpu_frame().and_then(crate::gpu::take_presented);
                    let _zone = crate::profile::zone!("pan join strip");
                    if let (Some(old_gpu), Some(new_gpu)) = (frame.gpu.as_ref(), strip_gpu.as_ref())
                        && let Some(gpu) = crate::gpu::blit_composite(
                            old_gpu,
                            [was.x, was.y, was.w, was.h],
                            new_gpu,
                            [strip.x, strip.y, strip.w, strip.h],
                            [to.x, to.y, to.w, to.h],
                        )
                    {
                        return Some(DisplayFrame {
                            id: super::next_frame_id(),
                            width: to.w as u32,
                            height: to.h as u32,
                            rgba: Vec::new(),
                            gpu: Some(gpu),
                            region: to.region(full),
                            histogram: frame.histogram.clone(),
                        });
                    }
                    match strip_gpu {
                        Some(gpu) => Some(joined(&frame, was, gpu.read_rgba(), strip, to, full)),
                        None => Some(joined(&frame, was, &rendered.take_rgba(), strip, to, full)),
                    }
                })
                .await;
            let _ = this.update(cx, |develop, cx| {
                develop.running = None;
                if let Some(made) = made
                    && develop.shown.get(&true) == Some(&base)
                {
                    let mut view = base.view.clone();
                    view["window"] = json!([to.x, to.y, to.w, to.h]);
                    view["pieced"] = json!(true);
                    develop.detail = Some(Arc::new(made));
                    develop.dropped_detail = false;
                    develop.shown.insert(true, Plan { view, region: to.region(full), ..base });
                    cx.notify();
                }
                develop.pump(cx);
            });
        })
        .detach();
        true
    }

    fn strip(&self) -> Option<Result<Strip, Ahead>> {
        let shown = self.shown.get(&true)?;
        let frame = self.detail.clone()?;
        let inputs = self.inputs()?;
        let wanted = plans(&inputs, self.target_zoom(), self.viewport, None).into_iter().find(|p| p.layer == Layer::Detail)?;
        if !same_look(shown, &wanted) || shown.level != wanted.level || shown.view["maxW"] != wanted.view["maxW"] {
            return None;
        }
        let was = Rect::of(shown)?;
        let full = full_of(shown)?;
        if (frame.width as usize, frame.height as usize) != (was.w, was.h) {
            return None;
        }
        let camera = camera_of(self.target_zoom(), self.native, self.viewport);
        let (at, to) = match ahead(was, full, visible_region(camera, self.native, self.viewport)) {
            Ahead::Strip(at, to) => (at, to),
            other => return Some(Err(other)),
        };
        let mut view = wanted.view.clone();
        view["window"] = json!([at.x, at.y, at.w, at.h]);
        let plan = Plan { view, region: at.region(full), ..wanted };
        Some(Ok(Strip { plan, base: shown.clone(), frame, was, at, to, full }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn painted(rect: Rect, base: u8) -> Vec<u8> {
        (0..rect.w * rect.h).flat_map(|i| [base, i as u8, 0, 255]).collect()
    }

    #[test]
    fn a_strip_joined_on_fills_the_new_window_from_both_sources() {
        let (was, strip) = (Rect { x: 10, y: 0, w: 4, h: 2 }, Rect { x: 14, y: 0, w: 2, h: 2 });
        let to = was.union(strip);
        let mut joined = vec![0u8; to.w * to.h * 4];
        blit(&mut joined, to, &painted(was, 1), was);
        blit(&mut joined, to, &painted(strip, 2), strip);
        let sources: Vec<u8> = joined.chunks(4).map(|p| p[0]).collect();
        assert_eq!(sources, [1, 1, 1, 1, 2, 2, 1, 1, 1, 1, 2, 2]);
        assert_eq!(&joined[4 * 4..4 * 4 + 4], &[2, 0, 0, 255]);
    }

    #[test]
    fn a_pan_inside_the_lead_needs_no_strip_and_one_past_it_needs_one_ahead() {
        let full = (4000, 6000);
        let shown = Rect { x: 1000, y: 1000, w: 1600, h: 1000 };
        let inside = Region { u0: 1200.0 / 4000.0, v0: 1150.0 / 6000.0, u1: 2400.0 / 4000.0, v1: 1850.0 / 6000.0 };
        assert!(matches!(ahead(shown, full, inside), Ahead::Covered));
        let right = Region { u0: 1500.0 / 4000.0, v0: 1150.0 / 6000.0, u1: 2550.0 / 4000.0, v1: 1850.0 / 6000.0 };
        let Ahead::Strip(strip, to) = ahead(shown, full, right) else { panic!("a strip to the right") };
        assert_eq!((strip.x, strip.w, strip.y, strip.h), (2600, STRIP, 1000, 1000));
        assert_eq!(to.right(), 2600 + STRIP);
        let far = Region { u0: 3000.0 / 4000.0, v0: 0.1, u1: 3900.0 / 4000.0, v1: 0.2 };
        assert!(matches!(ahead(shown, full, far), Ahead::Lost));
    }
}
