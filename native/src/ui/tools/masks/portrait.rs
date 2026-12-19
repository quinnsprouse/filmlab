use filmlab_engine::core::Engine;
use gpui_kit::{App, AppContext, Context};
use serde_json::{Value, json};

use super::commands::{active_mask_of, flash_selection, run_atomic, select_mask};
use super::model::{MaskOp, masks_of};
use super::state::{Interaction, State};
use crate::develop::{Sam3Context, Tool};
use crate::masks::segment::{self, MaskPhotoContext, PortraitMaskOutput, PortraitPart, PortraitRequest, RefineMethod};
use crate::semantics::sam3::{self, JobOwner};
use crate::semantics::vision;
use crate::ui::app::FilmlabApp;

type Cx<'a> = Context<'a, FilmlabApp>;

const INPUT_EDGE: u32 = 1536;
const INPUT_KEY: &str = "portrait";

fn render_input(ctx: &Sam3Context) -> Result<(Vec<u8>, usize, usize), String> {
    let decoded = ctx.decoded().or_else(|| ctx.decoded_best()).ok_or("The photo is still loading.")?;
    let mut engine = Engine::new();
    engine.insert(INPUT_KEY, decoded);
    let view = json!({"maxW": INPUT_EDGE, "maxH": INPUT_EDGE, "applyCrop": false}).to_string();
    let frame = engine.render_develop(INPUT_KEY, &ctx.settings, &view)?;
    Ok((frame.rgba, frame.width as usize, frame.height as usize))
}

pub fn portrait_present(app: &FilmlabApp, cx: &App) -> bool {
    let d = app.develop.read(cx);
    !sam3::portrait_targets(d.current_semantics().as_deref()).is_empty()
}

pub fn people_count(state: &State, photo: Option<&String>) -> usize {
    state.people.as_ref().filter(|(id, _)| Some(id) == photo).and_then(|(_, count)| *count).unwrap_or(0)
}

pub fn chosen_person(state: &State, photo: Option<&String>) -> Option<usize> {
    let count = people_count(state, photo);
    state.selected_person.filter(|person| count >= 2 && *person < count)
}

pub fn probe_people(app: &mut FilmlabApp, cx: &mut Cx) {
    let Some(photo) = app.develop.read(cx).photo_id.clone() else { return };
    if app.tools.masks.people.as_ref().is_some_and(|(id, _)| *id == photo) || !portrait_present(app, cx) {
        return;
    }
    let Some(ctx) = app.develop.read(cx).sam3_context() else { return };
    app.tools.masks.people = Some((photo.clone(), None));
    if app.tools.masks.selected_person.is_some() {
        app.tools.masks.selected_person = None;
    }
    cx.spawn(async move |this, cx| {
        let found = cx
            .background_spawn(async move {
                if let Some(found) = vision::cached_instances(&ctx.path) {
                    return Some(found);
                }
                let (rgba, w, h) = render_input(&ctx).ok()?;
                segment::detected_people(&ctx.path, &rgba, w, h)
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            if let Some((id, count)) = app.tools.masks.people.as_mut()
                && *id == photo
            {
                *count = Some(found.map_or(0, |people| people.person_instances.len()));
                cx.notify();
            }
        });
    })
    .detach();
}

fn combine_target(app: &mut FilmlabApp, op: Option<MaskOp>, cx: &mut Cx) -> Result<Option<(u32, MaskOp)>, String> {
    let Some(op) = op else { return Ok(None) };
    let photo = app.develop.read(cx).photo_id.clone();
    match (app.tools.masks.active_for(photo.as_ref()), op) {
        (Some(id), op) => Ok(Some((id, op))),
        (None, MaskOp::Add) => Ok(None),
        (None, _) => Err("Select a mask first, then ⌥-click a part to subtract it.".into()),
    }
}

pub fn apply_portrait(app: &mut FilmlabApp, part: PortraitPart, op: Option<MaskOp>, cx: &mut Cx) {
    let combine = match combine_target(app, op, cx) {
        Ok(combine) => combine,
        Err(message) => {
            app.tools.masks.error = Some(message);
            cx.notify();
            return;
        }
    };
    let Some(ctx) = app.develop.read(cx).sam3_context() else {
        app.tools.masks.error = Some("Open a photo first.".into());
        cx.notify();
        return;
    };
    let photo_gen = ctx.photo_gen;
    let person = chosen_person(&app.tools.masks, Some(&ctx.photo_id));
    let (req_id, _) = app.tools.masks.next_sam_request();
    let state = &mut app.tools.masks;
    state.error = None;
    state.interaction = Interaction::Adjust;
    state.describe = None;
    state.portrait_busy = Some(part);
    state.sam_busy = Some(match person {
        Some(index) => format!("Selecting {} of person {}…", part.label().to_lowercase(), index + 1),
        None => format!("Selecting {}…", part.label().to_lowercase()),
    });
    app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
    cx.notify();
    let request = PortraitRequest { part, person, refine: RefineMethod::Auto };
    cx.spawn(async move |this, cx| {
        let res = cx
            .background_spawn(async move {
                let (rgba, w, h) = render_input(&ctx)?;
                let decoded = ctx.decoded_best();
                let photo = MaskPhotoContext {
                    path: &ctx.path,
                    rgba: &rgba,
                    w,
                    h,
                    decoded: decoded.as_ref(),
                    settings: Some(&ctx.settings),
                    look_hash: ctx.look_hash,
                };
                segment::build_portrait_mask(&photo, &request, JobOwner::UiInteractive(photo_gen))
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
            if app.tools.masks.sam_req != req_id {
                return;
            }
            app.tools.masks.sam_busy = None;
            app.tools.masks.portrait_busy = None;
            let stale = {
                let d = app.develop.read(cx);
                d.photo_gen() != photo_gen || d.tool != Tool::Masks
            };
            if stale {
                cx.notify();
                return;
            }
            match res {
                Ok(found) => commit_portrait(app, part, combine, found, photo_gen, cx),
                Err(err) if err != "SAM 3 cancelled" => app.tools.masks.error = Some(err),
                Err(_) => {}
            }
            cx.notify();
        });
    })
    .detach();
}

fn commit_portrait(app: &mut FilmlabApp, part: PortraitPart, combine: Option<(u32, MaskOp)>, found: PortraitMaskOutput, photo_gen: u64, cx: &mut Cx) {
    let PortraitMaskOutput { seg, details, name, refine_strength, edge, .. } = found;
    let seg_val = serde_json::to_value(&seg).unwrap_or(Value::Null);
    let text = part.label().to_lowercase();
    let shaped = |id: Value, component: usize| {
        ("mask.update", json!({"id": id, "component": component, "shape": {"kind": "prompt", "text": text, "seg": seg_val, "edge": edge}}))
    };
    let committed = match combine {
        None => {
            let mut steps = vec![("mask.add", json!({"kind": "prompt", "text": text, "seg": seg_val, "name": name}))];
            if edge != 0.0 {
                steps.push(shaped(json!("$activeMask"), 0));
            }
            if refine_strength > 0.0 {
                steps.push(("mask.refine", json!({"id": "$activeMask", "value": refine_strength})));
            }
            run_atomic(app, &steps, &format!("Select {name}"), "mask.add", cx).and_then(|res| Some((res.first().and_then(active_mask_of)?, 0)))
        }
        Some((mask, op)) => {
            let Some(component) = masks_of(app, cx).iter().find(|m| m.id == mask).map(|m| m.components.len()) else { return };
            let mut steps = vec![("mask.addComponent", json!({"id": mask, "op": op.key(), "kind": "prompt", "text": text, "seg": seg_val}))];
            if edge != 0.0 {
                steps.push(shaped(json!(mask), component));
            }
            run_atomic(app, &steps, &format!("{} {name}", op.label()), "mask.component", cx).map(|_| (mask, component))
        }
    };
    let Some((mask_id, component)) = committed else { return };
    if !details.is_empty() {
        app.develop.update(cx, |d, dcx| {
            d.amend_mask_details(photo_gen, mask_id, component, &seg, details, dcx);
        });
    }
    select_mask(app, Some(mask_id), cx);
    flash_selection(app, mask_id, cx);
}
