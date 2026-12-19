use gpui_kit::*;

use super::commands::{choose_mask, commit_live_object, object_box, object_click, paint_stroke, pick_depth, sample_color, update_shape};
use super::geometry::{DragMove, moved_shape, offset, radial_contains};
use super::hover::{DEADBAND, instances, probe, target_at};
use super::model::{Pt, Shape};
use super::scene::Grip;
use super::state::{Drag, Interaction};
use crate::ui::app::FilmlabApp;

const GRIP_RADIUS: f64 = 10.0;
const MIN_STEP: f64 = 0.5;

fn distance(a: Pt, b: Pt) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

fn local(app: &FilmlabApp, position: Point<Pixels>) -> Pt {
    let origin = app.tools.masks.pointer.frame.origin;
    Pt::new(f64::from(f32::from(position.x - origin.x)), f64::from(f32::from(position.y - origin.y)))
}

fn inside(app: &FilmlabApp, at: Pt, position: Point<Pixels>) -> bool {
    let size = app.tools.masks.pointer.frame.size;
    at.x >= 0.0 && at.y >= 0.0 && at.x <= f64::from(f32::from(size.width)) && at.y <= f64::from(f32::from(size.height)) && app.on_stage(position)
}

fn grip_at(app: &FilmlabApp, at: Pt) -> Option<Grip> {
    let pointer = &app.tools.masks.pointer;
    let active = pointer.active;
    pointer
        .scene
        .grips
        .iter()
        .filter(|grip| distance(grip.at, at) < GRIP_RADIUS)
        .min_by(|a, b| (Some(a.mask) != active).cmp(&(Some(b.mask) != active)).then(distance(a.at, at).total_cmp(&distance(b.at, at))))
        .cloned()
}

fn body_grip(app: &FilmlabApp, at: Pt) -> Option<Grip> {
    let pointer = &app.tools.masks.pointer;
    let mask = pointer.masks.iter().find(|m| Some(m.id) == pointer.active)?;
    let space = pointer.space.as_ref()?;
    if let Some(first) = mask.components.first()
        && matches!(first.shape, Shape::Linear { .. })
    {
        return Some(Grip { mask: mask.id, component: 0, handle: 0, at, shape: first.shape.clone() });
    }
    let norm = *space.to_image(&[at]).first()?;
    let frame = (space.width, space.height);
    mask.components.iter().enumerate().find_map(|(component, c)| match &c.shape {
        Shape::Radial(r) if radial_contains(r, frame, norm) => Some(Grip { mask: mask.id, component, handle: 0, at, shape: c.shape.clone() }),
        _ => None,
    })
}

fn to_image(app: &FilmlabApp, at: Pt) -> Option<Pt> {
    app.tools.masks.pointer.space.as_ref()?.to_image(&[at]).first().copied()
}

fn begin_handle(app: &mut FilmlabApp, grip: Grip, at: Pt, cx: &mut Context<FilmlabApp>) {
    if Some(grip.mask) != app.tools.masks.pointer.active {
        choose_mask(app, Some(grip.mask), cx);
        app.tools.masks.pointer.active = Some(grip.mask);
    }
    if let Some(start) = to_image(app, at) {
        app.tools.masks.pointer.drag = Some(Drag::Handle { grip, start });
        app.tools.masks.engaged = true;
    }
}

pub fn down(app: &mut FilmlabApp, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<FilmlabApp>) {
    cx.stop_propagation();
    if event.button != MouseButton::Left {
        return;
    }
    if let Some(focus) = &app.tools.masks.focus {
        window.focus(focus, cx);
    }
    let at = local(app, event.position);
    app.tools.masks.hover.photo = None;
    match app.tools.masks.interaction {
        Interaction::Pick => {
            if let (Some(mask), Some(norm)) = (app.tools.masks.pointer.active, to_image(app, at)) {
                sample_color(app, mask, norm, event.modifiers.shift, cx);
            }
        }
        Interaction::PickDepth(mask, component) => {
            if let Some(norm) = to_image(app, at) {
                pick_depth(app, mask, component, norm, event.modifiers.shift, cx);
            }
        }
        Interaction::Paint(_) => {
            let pointer = &mut app.tools.masks.pointer;
            pointer.drag = Some(Drag::Paint { points: vec![at] });
            if app.tools.masks.hover.on_viewer {
                pointer.cursor = None;
            }
            app.tools.masks.engaged = true;
        }
        Interaction::Object(_) => {
            app.tools.masks.pointer.drag = Some(Drag::ObjectBox { start: at, current: at });
        }
        Interaction::Describe => {}
        Interaction::Adjust => {
            if let Some(grip) = grip_at(app, at).or_else(|| body_grip(app, at)) {
                begin_handle(app, grip, at, cx);
            }
        }
    }
    cx.notify();
}

fn hover_object(app: &mut FilmlabApp, at: Pt, cx: &mut Context<FilmlabApp>) {
    let state = &mut app.tools.masks;
    let objects = matches!(state.interaction, Interaction::Object(_));
    let norm = state.hover.view.filter(|_| objects).map(|view| view.apply(at));
    state.hover.pointer = norm;
    state.hover.photo = match norm {
        Some(norm) => instances(state, app.develop.read(cx)).and_then(|found| target_at(&found, norm)),
        None => None,
    };
    if objects {
        probe(app, at, cx);
    }
}

fn click_object(app: &mut FilmlabApp, at: Pt, exclude: bool, cx: &mut Context<FilmlabApp>) {
    let Some(norm) = to_image(app, at) else { return };
    let photo_gen = app.develop.read(cx).photo_gen();
    let state = &app.tools.masks;
    let live = state.pointer.space.as_ref().filter(|_| !exclude).and_then(|space| state.hover.primed_at(at, space, photo_gen));
    if !live.is_some_and(|live| commit_live_object(app, live, cx)) {
        object_click(app, norm, exclude, cx);
    }
}

fn hover(app: &mut FilmlabApp, at: Pt) {
    let adjusting = app.tools.masks.interaction == Interaction::Adjust;
    let grip = if adjusting { grip_at(app, at) } else { None };
    app.tools.masks.pointer.over_grip = adjusting && (grip.is_some() || body_grip(app, at).is_some());
    let pin = grip.filter(|g| g.handle == 0).map(|g| g.mask);
    if app.tools.masks.hovered != pin {
        app.tools.masks.hovered = pin;
    }
}

fn move_handle(app: &mut FilmlabApp, grip: &Grip, start: Pt, at: Pt, proportional: bool, cx: &mut Context<FilmlabApp>) {
    let Some(norm) = to_image(app, at) else { return };
    let Some(space) = app.tools.masks.pointer.space.as_ref() else { return };
    let frame = (space.width, space.height);
    let shape = moved_shape(&grip.shape, frame, &DragMove { handle: grip.handle, at: norm, delta: offset(start, norm), proportional });
    update_shape(app, grip.mask, grip.component, &shape, "Edit mask", cx);
}

pub fn moved(app: &mut FilmlabApp, event: &MouseMoveEvent, cx: &mut Context<FilmlabApp>) {
    let at = local(app, event.position);
    app.tools.masks.pointer.alt = event.modifiers.alt;
    if event.pressed_button != Some(MouseButton::Left) && app.tools.masks.pointer.drag.is_some() {
        end_drag(app, event.modifiers, cx);
    }
    let on_viewer = app.tools.masks.hover.on_viewer;
    let was_over = app.tools.masks.pointer.over_grip;
    let was_hovered = app.tools.masks.hovered;
    let was_cursor = app.tools.masks.pointer.cursor;
    let was_hovering = (app.tools.masks.hover.photo, app.tools.masks.hover.pointer.is_some());
    match app.tools.masks.pointer.drag.take() {
        Some(Drag::Paint { mut points }) => {
            if points.last().is_none_or(|last| distance(*last, at) >= MIN_STEP) {
                points.push(at);
            }
            if !on_viewer {
                app.tools.masks.pointer.cursor = Some(at);
            }
            app.tools.masks.pointer.drag = Some(Drag::Paint { points });
        }
        Some(Drag::Handle { grip, start }) => {
            move_handle(app, &grip, start, at, event.modifiers.alt, cx);
            app.tools.masks.pointer.drag = Some(Drag::Handle { grip, start });
        }
        Some(Drag::ObjectBox { start, .. }) => {
            app.tools.masks.pointer.cursor = Some(at);
            app.tools.masks.pointer.drag = Some(Drag::ObjectBox { start, current: at });
        }
        None => {
            let over = inside(app, at, event.position);
            app.tools.masks.pointer.cursor = over.then_some(at);
            if over {
                hover(app, at);
                hover_object(app, at, cx);
            } else {
                app.tools.masks.pointer.over_grip = false;
                app.tools.masks.hover.photo = None;
                app.tools.masks.hover.pointer = None;
            }
        }
    }
    if on_viewer && app.sync_viewer_mask(cx, true) {
        let state = &app.tools.masks;
        let brush_follows = matches!(state.interaction, Interaction::Paint(_)) && state.pointer.drag.is_none() && was_cursor != state.pointer.cursor;
        let handles_move = matches!(state.pointer.drag, Some(Drag::Handle { .. } | Drag::ObjectBox { .. }));
        if brush_follows || handles_move || was_over != state.pointer.over_grip || was_hovered != state.hovered {
            cx.notify();
        }
        return;
    }
    let state = &app.tools.masks;
    if state.pointer.cursor.is_some() || state.pointer.drag.is_some() || was_over != state.pointer.over_grip || was_hovering != (state.hover.photo, state.hover.pointer.is_some()) {
        cx.notify();
    }
}

fn end_drag(app: &mut FilmlabApp, modifiers: Modifiers, cx: &mut Context<FilmlabApp>) {
    let Some(drag) = app.tools.masks.pointer.drag.take() else { return };
    match drag {
        Drag::Paint { points } => {
            if let Some(space) = app.tools.masks.pointer.space.clone() {
                let mask = match app.tools.masks.interaction {
                    Interaction::Paint(mask) => mask,
                    _ => None,
                };
                let norm = space.to_image(&points);
                let erase = app.tools.masks.brush.erase != modifiers.alt;
                paint_stroke(app, mask, &norm, erase, modifiers.shift && points.len() == 1, cx);
            }
        }
        Drag::ObjectBox { start, current } => {
            if distance(start, current) < DEADBAND {
                click_object(app, start, modifiers.alt, cx);
            } else if let (Some(a), Some(b)) = (to_image(app, start), to_image(app, current)) {
                let x0 = a.x.min(b.x).clamp(0.0, 1.0) as f32;
                let y0 = a.y.min(b.y).clamp(0.0, 1.0) as f32;
                let x1 = a.x.max(b.x).clamp(0.0, 1.0) as f32;
                let y1 = a.y.max(b.y).clamp(0.0, 1.0) as f32;
                if x1 - x0 > 0.005 && y1 - y0 > 0.005 {
                    object_box(app, [x0, y0, x1, y1], cx);
                }
            }
        }
        Drag::Handle { .. } => {}
    }
    app.tools.masks.engaged = false;
    cx.notify();
}

pub fn up(app: &mut FilmlabApp, event: &MouseUpEvent, cx: &mut Context<FilmlabApp>) {
    end_drag(app, event.modifiers, cx);
}
