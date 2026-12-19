use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use gpui_kit::{AppContext, Context, Window};
use lightcraft_develop::SegMask;
use lightcraft_segment::MASK_SIDE;
use serde_json::{Value, json};

use super::hover::LiveMask;
use super::model::{CreateKind, DepthRange, MaskOp, Pt, Shape, masks_of};
use super::state::{DescribePrompt, Interaction, ObjectCandidates, PendingClicks};
use crate::cache::{self, Sam3Cached};
use crate::develop::Sam3Context;
use crate::develop::plans::Level;
use crate::model_queue::Priority;
use crate::semantics::sam3::{self, JobOwner, MaskTarget, SegmentRequest, TextDetailSpec, TextSegmentation};
use crate::ui::app::FilmlabApp;

type Cx<'a> = Context<'a, FilmlabApp>;

const DEPTH_PICK_SPAN: f64 = 0.12;

pub fn active_mask_of(result: &Value) -> Option<u32> {
    result.get("activeMask").and_then(Value::as_u64).map(|id| id as u32)
}

fn run(app: &mut FilmlabApp, command: &str, params: Value, label: &str, key: &str, cx: &mut Cx) -> Option<Value> {
    let out = app.develop.update(cx, |d, dcx| d.command(command, params, label, key, dcx));
    app.tools.masks.error = if out.is_some() { None } else { app.develop.read(cx).error.clone() };
    cx.notify();
    out
}

pub fn run_atomic(app: &mut FilmlabApp, steps: &[(&str, Value)], label: &str, key: &str, cx: &mut Cx) -> Option<Vec<Value>> {
    let out = app.develop.update(cx, |d, dcx| d.run_commands_atomic(steps, label, key, dcx));
    app.tools.masks.error = if out.is_some() { None } else { app.develop.read(cx).error.clone() };
    cx.notify();
    out
}

// why: `mask.select` only moves the engine's active mask and isn't an edit, so
// the history the command just wrote is put back
fn engine_select(app: &mut FilmlabApp, id: Option<u32>, cx: &mut Cx) {
    app.develop.update(cx, |d, _| {
        d.run("mask.select", json!({"id": id}));
    });
}

pub fn select_mask(app: &mut FilmlabApp, id: Option<u32>, cx: &mut Cx) {
    let photo = app.develop.read(cx).photo_id.clone();
    let state = &mut app.tools.masks;
    if state.active != id {
        state.object_candidates = None;
        state.object_box = None;
    }
    state.photo_id = photo;
    state.active = id;
    state.interaction = Interaction::Adjust;
    state.object_op = None;
    state.describe = None;
    state.error = None;
    cx.notify();
}

pub fn choose_mask(app: &mut FilmlabApp, id: Option<u32>, cx: &mut Cx) {
    engine_select(app, id, cx);
    select_mask(app, id, cx);
}

pub fn flash_selection(app: &mut FilmlabApp, id: u32, cx: &mut Cx) {
    app.tools.masks.flash_mask = Some(id);
    app.tools.masks.flash_task = Some(cx.spawn(async move |this, cx| {
        cx.background_executor().timer(Duration::from_millis(1400)).await;
        let _ = this.update(cx, |app, cx| {
            if app.tools.masks.flash_mask == Some(id) {
                app.tools.masks.flash_mask = None;
                cx.notify();
            }
        });
    }));
}

struct DetailJob {
    prompt: String,
    exclude: Option<String>,
    threshold: f32,
    cache_id: Option<String>,
    gate_person: bool,
    gate_face: bool,
    refine_with_tracker: bool,
    skin_complete: bool,
}

fn spawn_text_detail(ctx: Sam3Context, target_slot: (u32, usize), job: DetailJob, result: TextSegmentation, cx: &mut Cx) {
    let (mask_id, comp) = target_slot;
    let TextSegmentation { seg, logits: coarse_logits, boxes, .. } = result;
    let rects = sam3::plan_detail_regions(&coarse_logits, &boxes, lightcraft_develop::segmask::MAX_DETAIL);
    if rects.is_empty() {
        return;
    }
    let photo_gen = ctx.photo_gen;
    let start_epoch = cache::epoch();
    cx.spawn(async move |this, cx| {
        let mut collected: Vec<SegMask> = Vec::with_capacity(rects.len());
        let expected_seg = seg.clone();
        for rect in rects {
            let ctx_step = ctx.clone();
            let prompt_step = job.prompt.clone();
            let exclude_step = job.exclude.clone();
            let threshold = job.threshold;
            let coarse_step = coarse_logits.clone();
            let gate_person = job.gate_person;
            let gate_face = job.gate_face;
            let refine_with_tracker = job.refine_with_tracker;
            let skin_complete = job.skin_complete;
            let patch = cx
                .background_spawn(async move {
                    let decoded = ctx_step.decoded_best();
                    let req = SegmentRequest {
                        photo_key: &ctx_step.encoded_key,
                        path: &ctx_step.path,
                        facts: &ctx_step.facts,
                        settings: &ctx_step.settings,
                        look_hash: ctx_step.look_hash,
                        decoded,
                        semantics: ctx_step.semantics.as_deref(),
                        owner: JobOwner::UiDetail(photo_gen),
                        cancel: None,
                    };
                    let spec = TextDetailSpec {
                        text: &prompt_step,
                        exclude: exclude_step.as_deref(),
                        threshold,
                        gate_person,
                        gate_face,
                        refine_with_tracker,
                        skin_complete,
                    };
                    sam3::segment_text_detail(&req, &spec, &coarse_step, rect, Priority::DetailSam3)
                })
                .await;
            let Ok(Some(p)) = patch else {
                if patch.is_err() {
                    break;
                }
                continue;
            };
            collected.push(p);
            let snapshot = collected.clone();
            let seg_check = expected_seg.clone();
            let keep_going = this
                .update(cx, |app, cx| {
                    app.develop.update(cx, |d, dcx| {
                        let applied = d.amend_mask_details(photo_gen, mask_id, comp, &seg_check, snapshot, dcx);
                        d.touch_sam3(dcx);
                        applied
                    })
                })
                .unwrap_or(false);
            if !keep_going {
                return;
            }
        }
        if !collected.is_empty() {
            let path_c = ctx.path.clone();
            let look_hash = ctx.look_hash;
            let cache_id = job.cache_id;
            let prompt_key = if job.refine_with_tracker {
                format!("tr:{}", job.prompt.to_lowercase())
            } else {
                job.prompt.to_lowercase()
            };
            cx.background_spawn(async move {
                let file_key = cache::key(&path_c);
                let cached = Sam3Cached { coarse: Some(expected_seg), details: collected, boxes };
                if let Some(cid) = cache_id.as_deref() {
                    sam3::cache_put(file_key, look_hash, cid, cached.clone(), start_epoch);
                }
                sam3::cache_put(file_key, look_hash, &prompt_key, cached, start_epoch);
            })
            .await;
        }
    })
    .detach();
}

fn spawn_prompt_detail(
    ctx: Sam3Context,
    target_slot: (u32, usize),
    clicks: Vec<[f32; 3]>,
    box_rect: Option<[f32; 4]>,
    seg: SegMask,
    coarse_logits: Vec<f32>,
    cx: &mut Cx,
) {
    let (mask_id, comp) = target_slot;
    let rects = sam3::plan_detail_regions(&coarse_logits, &[], 2);
    if rects.is_empty() {
        return;
    }
    let photo_gen = ctx.photo_gen;
    cx.spawn(async move |this, cx| {
        let mut collected: Vec<SegMask> = Vec::with_capacity(rects.len());
        let expected_seg = seg.clone();
        for rect in rects {
            let ctx_step = ctx.clone();
            let clicks_step = clicks.clone();
            let coarse_step = coarse_logits.clone();
            let patch = cx
                .background_spawn(async move {
                    let decoded = ctx_step.decoded_best();
                    let req = SegmentRequest {
                        photo_key: &ctx_step.encoded_key,
                        path: &ctx_step.path,
                        facts: &ctx_step.facts,
                        settings: &ctx_step.settings,
                        look_hash: ctx_step.look_hash,
                        decoded,
                        semantics: ctx_step.semantics.as_deref(),
                        owner: JobOwner::UiDetail(photo_gen),
                        cancel: None,
                    };
                    sam3::segment_prompt_detail(&req, &clicks_step, box_rect, &coarse_step, rect, Priority::DetailSam3)
                })
                .await;
            let Ok(Some(p)) = patch else {
                if patch.is_err() {
                    break;
                }
                continue;
            };
            collected.push(p);
            let snapshot = collected.clone();
            let seg_check = expected_seg.clone();
            let keep_going = this
                .update(cx, |app, cx| {
                    app.develop.update(cx, |d, dcx| {
                        let applied = d.amend_mask_details(photo_gen, mask_id, comp, &seg_check, snapshot, dcx);
                        d.touch_sam3(dcx);
                        applied
                    })
                })
                .unwrap_or(false);
            if !keep_going {
                return;
            }
        }
    })
    .detach();
}

pub fn apply_target(app: &mut FilmlabApp, target: MaskTarget, combine: Option<(u32, MaskOp)>, cx: &mut Cx) {
    if !sam3::available() {
        app.tools.masks.error = Some(sam3::missing_model_message());
        cx.notify();
        return;
    }
    let Some(ctx) = app.develop.read(cx).sam3_context() else {
        app.tools.masks.error = Some("Open a photo first.".into());
        cx.notify();
        return;
    };
    let photo_gen = ctx.photo_gen;
    let (req_id, cancel) = app.tools.masks.next_sam_request();
    app.tools.masks.error = None;
    app.tools.masks.interaction = Interaction::Adjust;
    app.tools.masks.describe = None;
    app.tools.masks.sam_busy = Some(format!("Selecting {}…", target.label));
    app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
    cx.notify();
    cx.spawn(async move |this, cx| {
        let res = cx
            .background_spawn(async move {
                let decoded = ctx.decoded();
                let req = SegmentRequest {
                    photo_key: &ctx.encoded_key,
                    path: &ctx.path,
                    facts: &ctx.facts,
                    settings: &ctx.settings,
                    look_hash: ctx.look_hash,
                    decoded,
                    semantics: ctx.semantics.as_deref(),
                    owner: JobOwner::UiInteractive(photo_gen),
                    cancel: Some(&cancel),
                };
                sam3::segment_target(&req, target)
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
            if app.tools.masks.sam_req != req_id {
                return;
            }
            app.tools.masks.sam_busy = None;
            if app.develop.read(cx).photo_gen() != photo_gen || app.develop.read(cx).tool != crate::develop::Tool::Masks {
                cx.notify();
                return;
            }
            match res {
                Ok(Some(found)) => {
                    let seg_val = serde_json::to_value(&found.seg).unwrap_or(Value::Null);
                    let committed = match combine {
                        Some((mask_id, op)) => {
                            let label = format!("{} {}", op.key(), target.label);
                            let mut params = json!({"id": mask_id, "op": op.key(), "kind": "prompt", "text": target.prompt, "seg": seg_val});
                            if target.invert_component {
                                params["invert"] = json!(true);
                            }
                            run(app, "mask.addComponent", params, &label, "mask.component", cx).and_then(|_| {
                                let comp = masks_of(app, cx).iter().find(|m| m.id == mask_id)?.components.len().checked_sub(1)?;
                                Some((mask_id, comp))
                            })
                        }
                        None => {
                            let label = format!("Select {}", target.label);
                            let mut steps: Vec<(&str, Value)> = vec![
                                ("mask.add", json!({"kind": "prompt", "text": target.prompt, "seg": seg_val})),
                                ("mask.rename", json!({"id": "$activeMask", "name": target.label})),
                            ];
                            if target.invert_component {
                                steps.push(("mask.component", json!({"id": "$activeMask", "component": 0, "action": "invert"})));
                            }
                            if target.default_refine > 0.0 {
                                steps.push(("mask.refine", json!({"id": "$activeMask", "value": target.default_refine})));
                            }
                            run_atomic(app, &steps, &label, "mask.add", cx).and_then(|res| {
                                let id = res.first().and_then(active_mask_of)?;
                                Some((id, 0))
                            })
                        }
                    };
                    if let Some((mask_id, comp)) = committed {
                        if !found.details.is_empty() {
                            app.develop.update(cx, |d, dcx| {
                                d.amend_mask_details(photo_gen, mask_id, comp, &found.seg, found.details, dcx);
                            });
                        } else if let Some(detail_ctx) = app.develop.read(cx).sam3_context() {
                            let cache_id = format!("target:{}:{}", target.key, target.prompt);
                            let job = DetailJob {
                                prompt: target.prompt.to_string(),
                                exclude: target.exclude_prompt.map(str::to_string),
                                threshold: target.threshold,
                                cache_id: Some(cache_id),
                                gate_person: target.gate_by_person,
                                gate_face: target.gate_by_face,
                                refine_with_tracker: target.refine_with_tracker,
                                skin_complete: target.skin_complete,
                            };
                            spawn_text_detail(detail_ctx, (mask_id, comp), job, found, cx);
                        }
                        select_mask(app, Some(mask_id), cx);
                        flash_selection(app, mask_id, cx);
                    }
                }
                Ok(None) => {
                    app.tools.masks.error = Some(format!("No {} found in this photo.", target.label.to_lowercase()));
                }
                Err(err) if err != "SAM 3 cancelled" => {
                    app.tools.masks.error = Some(err);
                }
                Err(_) => {}
            }
            cx.notify();
        });
    })
    .detach();
}

pub fn begin_describe(app: &mut FilmlabApp, target: Option<(u32, MaskOp)>, window: Option<&mut Window>, cx: &mut Cx) {
    if !sam3::available() {
        app.tools.masks.error = Some(sam3::missing_model_message());
        cx.notify();
        return;
    }
    let focus = cx.focus_handle();
    if let Some(window) = window {
        window.focus(&focus, cx);
    }
    app.tools.masks.error = None;
    app.tools.masks.object_op = None;
    app.tools.masks.interaction = Interaction::Describe;
    app.tools.masks.describe = Some(DescribePrompt { draft: String::new(), focus, target });
    cx.notify();
}

pub fn cancel_describe(app: &mut FilmlabApp, cx: &mut Cx) {
    app.tools.masks.describe = None;
    if app.tools.masks.interaction == Interaction::Describe {
        app.tools.masks.interaction = Interaction::Adjust;
    }
    cx.notify();
}

pub fn submit_describe(app: &mut FilmlabApp, cx: &mut Cx) {
    let Some(prompt) = app.tools.masks.describe.take() else { return };
    let text = prompt.draft.trim().to_string();
    if text.is_empty() {
        app.tools.masks.interaction = Interaction::Adjust;
        cx.notify();
        return;
    }
    let Some(ctx) = app.develop.read(cx).sam3_context() else {
        app.tools.masks.error = Some("Open a photo first.".into());
        cx.notify();
        return;
    };
    let photo_gen = ctx.photo_gen;
    let target = prompt.target;
    let (req_id, cancel) = app.tools.masks.next_sam_request();
    app.tools.masks.error = None;
    app.tools.masks.interaction = Interaction::Adjust;
    app.tools.masks.sam_busy = Some(format!("Finding “{text}”…"));
    app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
    cx.notify();
    let query = text.clone();
    cx.spawn(async move |this, cx| {
        let res = cx
            .background_spawn(async move {
                let decoded = ctx.decoded();
                let req = SegmentRequest {
                    photo_key: &ctx.encoded_key,
                    path: &ctx.path,
                    facts: &ctx.facts,
                    settings: &ctx.settings,
                    look_hash: ctx.look_hash,
                    decoded,
                    semantics: ctx.semantics.as_deref(),
                    owner: JobOwner::UiInteractive(photo_gen),
                    cancel: Some(&cancel),
                };
                sam3::segment_text_ex(&req, &query)
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
            if app.tools.masks.sam_req != req_id {
                return;
            }
            app.tools.masks.sam_busy = None;
            if app.develop.read(cx).photo_gen() != photo_gen || app.develop.read(cx).tool != crate::develop::Tool::Masks {
                cx.notify();
                return;
            }
            match res {
                Ok(Some(found)) => {
                    let seg_val = serde_json::to_value(&found.seg).unwrap_or(Value::Null);
                    let created = match target {
                        Some((mask, op)) => {
                            let label = format!("{} “{text}”", op.key());
                            let params = json!({"id": mask, "op": op.key(), "kind": "prompt", "text": text, "seg": seg_val});
                            run(app, "mask.addComponent", params, &label, "mask.component", cx).and_then(|_| {
                                let comp = masks_of(app, cx).iter().find(|m| m.id == mask)?.components.len().checked_sub(1)?;
                                Some((mask, comp))
                            })
                        }
                        None => {
                            let label = format!("Select “{text}”");
                            let steps = [
                                ("mask.add", json!({"kind": "prompt", "text": text, "seg": seg_val})),
                                ("mask.refine", json!({"id": "$activeMask", "value": 60.0})),
                            ];
                            run_atomic(app, &steps, &label, "mask.add", cx).and_then(|res| Some((res.first().and_then(active_mask_of)?, 0)))
                        }
                    };
                    if let Some((mask_id, comp)) = created {
                        if !found.details.is_empty() {
                            app.develop.update(cx, |d, dcx| {
                                d.amend_mask_details(photo_gen, mask_id, comp, &found.seg, found.details, dcx);
                            });
                        } else if let Some(detail_ctx) = app.develop.read(cx).sam3_context() {
                            let job = DetailJob {
                                prompt: text.clone(),
                                exclude: None,
                                threshold: 0.45,
                                cache_id: None,
                                gate_person: false,
                                gate_face: false,
                                refine_with_tracker: true,
                                skin_complete: false,
                            };
                            spawn_text_detail(detail_ctx, (mask_id, comp), job, found, cx);
                        }
                        select_mask(app, Some(mask_id), cx);
                        flash_selection(app, mask_id, cx);
                    }
                }
                Ok(None) => {
                    app.tools.masks.error = Some(format!("Nothing matching “{text}” was found."));
                }
                Err(err) if err != "SAM 3 cancelled" => {
                    app.tools.masks.error = Some(err);
                }
                Err(_) => {}
            }
            cx.notify();
        });
    })
    .detach();
}

enum ObjectOutcome {
    Single(SegMask, Vec<f32>),
    Multi(sam3::ClicksMultiResult),
}

fn dispatch_object_clicks(app: &mut FilmlabApp, pending: PendingClicks, cx: &mut Cx) {
    let Some(ctx) = app.develop.read(cx).sam3_context() else { return };
    let PendingClicks { mid_comp, hint, exclude, box_rect, edge } = pending;
    let mut clicks: Vec<[f32; 3]> = if box_rect.is_some() && hint.len() == 1 && exclude.is_empty() {
        Vec::new()
    } else {
        hint.iter().map(|p| [p.x as f32, p.y as f32, 1.0]).collect()
    };
    clicks.extend(exclude.iter().map(|p| [p.x as f32, p.y as f32, 0.0]));
    let multi_mode = box_rect.is_none() && clicks.len() == 1 && clicks[0][2] > 0.5;
    let photo_gen = ctx.photo_gen;
    let op = app.tools.masks.object_op;
    let (req_id, cancel) = app.tools.masks.next_sam_request();
    app.tools.masks.error = None;
    app.tools.masks.sam_busy = Some("Selecting…".into());
    app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
    cx.notify();
    let clicks_for_detail = clicks.clone();
    cx.spawn(async move |this, cx| {
        let res = cx
            .background_spawn(async move {
                let decoded = ctx.decoded();
                let req = SegmentRequest {
                    photo_key: &ctx.encoded_key,
                    path: &ctx.path,
                    facts: &ctx.facts,
                    settings: &ctx.settings,
                    look_hash: ctx.look_hash,
                    decoded,
                    semantics: ctx.semantics.as_deref(),
                    owner: JobOwner::UiInteractive(photo_gen),
                    cancel: Some(&cancel),
                };
                if multi_mode {
                    sam3::segment_clicks_multi_ex(&req, &clicks).map(ObjectOutcome::Multi)
                } else {
                    sam3::segment_prompt_ex(&req, &clicks, box_rect).map(|(s, l)| ObjectOutcome::Single(s, l))
                }
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
            if app.tools.masks.sam_req != req_id {
                return;
            }
            app.tools.masks.sam_busy = None;
            if app.develop.read(cx).photo_gen() != photo_gen || app.develop.read(cx).tool != crate::develop::Tool::Masks {
                app.tools.masks.pending_clicks = None;
                cx.notify();
                return;
            }
            match res {
                Ok(outcome) => {
                    let (seg, logits, candidates) = match outcome {
                        ObjectOutcome::Single(s, l) => (s, l, None),
                        ObjectOutcome::Multi(m) => {
                            let (s, l) = m.candidates[m.best].clone();
                            (s, l, Some((m.best, m.candidates)))
                        }
                    };
                    let found = FoundObject { mid_comp, hint: &hint, exclude: &exclude, edge, seg: &seg };
                    if let Some((mid, comp)) = place_object(app, found, op, cx) {
                        app.tools.masks.object_box = box_rect;
                        app.tools.masks.object_candidates = candidates.map(|(selected, items)| ObjectCandidates {
                            mask_id: mid,
                            comp,
                            selected,
                            clicks: clicks_for_detail.clone(),
                            items,
                        });
                        if let Some(mut queued) = app.tools.masks.pending_clicks.take() {
                            queued.mid_comp = Some((mid, comp));
                            if queued.box_rect.is_none() {
                                queued.box_rect = box_rect;
                            }
                            dispatch_object_clicks(app, queued, cx);
                            return;
                        }
                        if let Some(detail_ctx) = app.develop.read(cx).sam3_context() {
                            spawn_prompt_detail(detail_ctx, (mid, comp), clicks_for_detail, box_rect, seg, logits, cx);
                        }
                    }
                }
                Err(err) if err != "SAM 3 cancelled" => {
                    app.tools.masks.pending_clicks = None;
                    app.tools.masks.error = Some(err);
                }
                Err(_) => {}
            }
            cx.notify();
        });
    })
    .detach();
}

struct FoundObject<'a> {
    mid_comp: Option<(u32, usize)>,
    hint: &'a [Pt],
    exclude: &'a [Pt],
    edge: f64,
    seg: &'a SegMask,
}

fn place_object(app: &mut FilmlabApp, found: FoundObject<'_>, op: Option<(u32, MaskOp)>, cx: &mut Cx) -> Option<(u32, usize)> {
    let FoundObject { mid_comp, hint, exclude, edge, seg } = found;
    let seg_val = serde_json::to_value(seg).unwrap_or(Value::Null);
    let pts_arr = |pts: &[Pt]| pts.iter().map(|p| json!([p.x, p.y])).collect::<Vec<_>>();
    let pts_obj = |pts: &[Pt]| pts.iter().map(|p| json!({"x": p.x, "y": p.y})).collect::<Vec<_>>();
    let (mid, comp) = match mid_comp {
        Some((mid, comp)) => {
            let shape = json!({
                "kind": "object",
                "hint": pts_obj(hint),
                "exclude": pts_obj(exclude),
                "seg": seg_val,
                "detail": [],
                "edge": edge,
            });
            run(app, "mask.update", json!({"id": mid, "component": comp, "shape": shape}), "Refine object", &format!("mask.object:{mid}:{comp}"), cx)
                .map(|_| (mid, comp))
        }
        None => match op {
            Some((mask, mop)) => {
                let params = json!({"id": mask, "op": mop.key(), "kind": "object", "points": pts_arr(hint), "exclude": pts_arr(exclude), "seg": seg_val});
                run(app, "mask.addComponent", params, &format!("{} object", mop.key()), "mask.component", cx).and_then(|_| {
                    let comp = masks_of(app, cx).iter().find(|m| m.id == mask)?.components.len().checked_sub(1)?;
                    Some((mask, comp))
                })
            }
            None => {
                let params = json!({"kind": "object", "points": pts_arr(hint), "exclude": pts_arr(exclude), "seg": seg_val});
                let steps = [("mask.add", params), ("mask.refine", json!({"id": "$activeMask", "value": 60.0}))];
                run_atomic(app, &steps, "Select object", "mask.add", cx).and_then(|res| Some((res.first().and_then(active_mask_of)?, 0)))
            }
        },
    }?;
    select_mask(app, Some(mid), cx);
    app.tools.masks.interaction = Interaction::Object(Some((mid, comp)));
    flash_selection(app, mid, cx);
    Some((mid, comp))
}

pub fn commit_live_object(app: &mut FilmlabApp, live: LiveMask, cx: &mut Cx) -> bool {
    let state = &app.tools.masks;
    if state.sam_busy.is_some() || state.interaction != Interaction::Object(None) || state.object_box.is_some() {
        return false;
    }
    let Some(ctx) = app.develop.read(cx).sam3_context() else { return false };
    if ctx.encoded_key != live.photo_key || ctx.photo_gen != live.photo_gen {
        return false;
    }
    let logits = sam3::hover_logits(&live.mask);
    if !logits.iter().any(|l| *l > 0.0) {
        return false;
    }
    let seg = SegMask::from_logits(MASK_SIDE, &logits);
    let (req_id, cancel) = app.tools.masks.next_sam_request();
    app.tools.masks.error = None;
    let op = app.tools.masks.object_op;
    let hint = [live.norm];
    let found = FoundObject { mid_comp: None, hint: &hint, exclude: &[], edge: 0.0, seg: &seg };
    if let Some(slot) = place_object(app, found, op, cx) {
        app.develop.update(cx, |d, dcx| d.touch_sam3(dcx));
        let clicks = vec![[live.norm.x as f32, live.norm.y as f32, 1.0]];
        refine_live_object(ctx, LivePlacement { slot, clicks, seg, logits, req_id, cancel }, cx);
    }
    cx.notify();
    true
}

struct LivePlacement {
    slot: (u32, usize),
    clicks: Vec<[f32; 3]>,
    seg: SegMask,
    logits: Vec<f32>,
    req_id: u64,
    cancel: Arc<AtomicBool>,
}

fn refine_live_object(ctx: Sam3Context, placed: LivePlacement, cx: &mut Cx) {
    let LivePlacement { slot, clicks, seg, logits, req_id, cancel } = placed;
    let photo_gen = ctx.photo_gen;
    let asked = ctx.clone();
    let asked_clicks = clicks.clone();
    cx.spawn(async move |this, cx| {
        let scopes = cx
            .background_spawn(async move {
                let req = SegmentRequest {
                    photo_key: &asked.encoded_key,
                    path: &asked.path,
                    facts: &asked.facts,
                    settings: &asked.settings,
                    look_hash: asked.look_hash,
                    decoded: asked.decoded(),
                    semantics: asked.semantics.as_deref(),
                    owner: JobOwner::UiInteractive(photo_gen),
                    cancel: Some(&cancel),
                };
                sam3::segment_clicks_multi_ex(&req, &asked_clicks)
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            let state = &app.tools.masks;
            if state.sam_req != req_id || state.interaction != Interaction::Object(Some(slot)) || app.develop.read(cx).photo_gen() != photo_gen {
                return;
            }
            if let Ok(scopes) = scopes {
                let selected = closest_scope(&logits, &scopes.candidates);
                app.tools.masks.object_candidates =
                    Some(ObjectCandidates { mask_id: slot.0, comp: slot.1, selected, clicks: clicks.clone(), items: scopes.candidates });
                cx.notify();
            }
            spawn_prompt_detail(ctx, slot, clicks, None, seg, logits, cx);
        });
    })
    .detach();
}

fn closest_scope(logits: &[f32], candidates: &[(SegMask, Vec<f32>)]) -> usize {
    let iou = |other: &[f32]| {
        let (both, either) = logits.iter().zip(other).fold((0usize, 0usize), |(both, either), (a, b)| {
            let (a, b) = (*a > 0.0, *b > 0.0);
            (both + usize::from(a && b), either + usize::from(a || b))
        });
        if either == 0 { 0.0 } else { both as f64 / either as f64 }
    };
    candidates.iter().enumerate().max_by(|a, b| iou(&a.1.1).total_cmp(&iou(&b.1.1))).map_or(0, |(index, _)| index)
}

pub fn choose_object_scope(app: &mut FilmlabApp, index: usize, cx: &mut Cx) {
    let Some(cands) = app.tools.masks.object_candidates.as_mut() else { return };
    if index >= cands.items.len() || cands.selected == index {
        return;
    }
    cands.selected = index;
    let mask_id = cands.mask_id;
    let comp = cands.comp;
    let clicks = cands.clicks.clone();
    let (seg, logits) = cands.items[index].clone();
    let photo_gen = app.develop.read(cx).photo_gen();
    let changed = app.develop.update(cx, |d, dcx| d.replace_mask_component_seg(photo_gen, mask_id, comp, seg.clone(), dcx));
    if changed {
        flash_selection(app, mask_id, cx);
        if let Some(detail_ctx) = app.develop.read(cx).sam3_context() {
            spawn_prompt_detail(detail_ctx, (mask_id, comp), clicks, None, seg, logits, cx);
        }
    }
    cx.notify();
}

pub fn object_box(app: &mut FilmlabApp, rect: [f32; 4], cx: &mut Cx) {
    let center = Pt::new(f64::from(0.5 * (rect[0] + rect[2])), f64::from(0.5 * (rect[1] + rect[3])));
    let mid_comp = match app.tools.masks.interaction {
        Interaction::Object(Some(pair)) => Some(pair),
        _ => None,
    };
    let edge = mid_comp
        .and_then(|(mid, comp)| {
            masks_of(app, cx)
                .iter()
                .find(|m| m.id == mid)
                .and_then(|m| m.components.get(comp))
                .and_then(|c| match &c.shape {
                    Shape::Object { edge, .. } => Some(*edge),
                    _ => None,
                })
        })
        .unwrap_or(0.0);
    let pending = PendingClicks { mid_comp, hint: vec![center], exclude: Vec::new(), box_rect: Some(rect), edge };
    if app.tools.masks.sam_busy.is_some() {
        app.tools.masks.pending_clicks = Some(pending);
        return;
    }
    dispatch_object_clicks(app, pending, cx);
}

pub fn object_click(app: &mut FilmlabApp, norm: Pt, exclude: bool, cx: &mut Cx) {
    let cur_box = app.tools.masks.object_box;
    if app.tools.masks.sam_busy.is_some() {
        if let Some(queued) = app.tools.masks.pending_clicks.as_mut() {
            if exclude {
                queued.exclude.push(norm);
            } else {
                queued.hint.push(norm);
            }
        } else if let Interaction::Object(Some((mid, comp))) = app.tools.masks.interaction
            && let Some(Shape::Object { mut hint, exclude: mut excludes, edge }) = masks_of(app, cx)
                .iter()
                .find(|m| m.id == mid)
                .and_then(|m| m.components.get(comp))
                .map(|c| c.shape.clone())
        {
            if exclude {
                excludes.push(norm);
            } else {
                hint.push(norm);
            }
            app.tools.masks.pending_clicks = Some(PendingClicks { mid_comp: Some((mid, comp)), hint, exclude: excludes, box_rect: cur_box, edge });
        } else if !exclude {
            app.tools.masks.pending_clicks = Some(PendingClicks { mid_comp: None, hint: vec![norm], exclude: Vec::new(), box_rect: None, edge: 0.0 });
        }
        return;
    }
    let existing = match app.tools.masks.interaction {
        Interaction::Object(Some((mid, comp))) => masks_of(app, cx)
            .iter()
            .find(|m| m.id == mid)
            .and_then(|m| m.components.get(comp))
            .and_then(|c| match &c.shape {
                Shape::Object { hint, exclude, edge } => Some((mid, comp, hint.clone(), exclude.clone(), *edge)),
                _ => None,
            }),
        _ => None,
    };
    let (mid_comp, mut hint, mut excludes, edge) = match existing {
        Some((mid, comp, h, e, edge)) => (Some((mid, comp)), h, e, edge),
        None => {
            if exclude {
                app.tools.masks.error = Some("Click or drag a box first before ⌥-clicking to exclude.".into());
                cx.notify();
                return;
            }
            (None, Vec::new(), Vec::new(), 0.0)
        }
    };
    if exclude {
        excludes.push(norm);
    } else {
        hint.push(norm);
    }
    dispatch_object_clicks(app, PendingClicks { mid_comp, hint, exclude: excludes, box_rect: cur_box, edge }, cx);
}

pub fn add_mask(app: &mut FilmlabApp, kind: CreateKind, window: Option<&mut Window>, cx: &mut Cx) {
    if kind == CreateKind::Brush {
        engine_select(app, None, cx);
        select_mask(app, None, cx);
        app.tools.masks.interaction = Interaction::Paint(None);
        return;
    }
    if kind == CreateKind::Object {
        if !sam3::available() {
            app.tools.masks.error = Some(sam3::missing_model_message());
            cx.notify();
            return;
        }
        engine_select(app, None, cx);
        select_mask(app, None, cx);
        app.tools.masks.interaction = Interaction::Object(None);
        cx.notify();
        return;
    }
    if kind == CreateKind::Prompt {
        begin_describe(app, None, window, cx);
        return;
    }
    if matches!(kind, CreateKind::Sky | CreateKind::Subject | CreateKind::Background)
        && sam3::available()
        && let Some(target) = sam3::target_by_key(kind.key())
    {
        apply_target(app, target, None, cx);
        return;
    }
    if kind == CreateKind::DepthRange {
        return add_depth_mask(app, cx);
    }
    let label = format!("Add {}", kind.label().to_lowercase());
    let Some(result) = run(app, "mask.add", json!({"kind": kind.key()}), &label, "mask.add", cx) else { return };
    select_mask(app, active_mask_of(&result), cx);
    if kind == CreateKind::ColorRange {
        app.tools.masks.interaction = Interaction::Pick;
    }
}

pub fn add_component(app: &mut FilmlabApp, mask: u32, op: MaskOp, kind: CreateKind, cx: &mut Cx) {
    if kind == CreateKind::Object {
        if !sam3::available() {
            app.tools.masks.error = Some(sam3::missing_model_message());
            cx.notify();
            return;
        }
        select_mask(app, Some(mask), cx);
        app.tools.masks.object_op = Some((mask, op));
        app.tools.masks.interaction = Interaction::Object(None);
        cx.notify();
        return;
    }
    if kind == CreateKind::Prompt {
        begin_describe(app, Some((mask, op)), None, cx);
        return;
    }
    if matches!(kind, CreateKind::Sky | CreateKind::Subject | CreateKind::Background)
        && sam3::available()
        && let Some(target) = sam3::target_by_key(kind.key())
    {
        apply_target(app, target, Some((mask, op)), cx);
        return;
    }
    if kind == CreateKind::DepthRange {
        return add_depth_component(app, mask, op, cx);
    }
    if kind != CreateKind::Brush || op != MaskOp::Add {
        let label = format!("{} {}", op.key(), kind.label().to_lowercase());
        let params = json!({"id": mask, "op": op.key(), "kind": kind.key()});
        if run(app, "mask.addComponent", params, &label, "mask.component", cx).is_none() {
            return;
        }
    }
    select_mask(app, Some(mask), cx);
    match kind {
        CreateKind::ColorRange => app.tools.masks.interaction = Interaction::Pick,
        CreateKind::Brush => app.tools.masks.interaction = Interaction::Paint(Some(mask)),
        _ => {}
    }
}

fn subject_plane_shape() -> Value {
    Shape::Depth(DepthRange::SUBJECT_PLANE).params()
}

// why: LightCraft's `mask.add` and `mask.addComponent` don't take a `depthRange` kind,
// so the component is added as a luminance range and reshaped in the same history step
fn add_depth_mask(app: &mut FilmlabApp, cx: &mut Cx) {
    let steps = [
        ("mask.add", json!({"kind": CreateKind::LuminanceRange.key(), "name": CreateKind::DepthRange.label()})),
        ("mask.update", json!({"id": "$activeMask", "component": 0, "shape": subject_plane_shape()})),
    ];
    if let Some(result) = run_atomic(app, &steps, "Add depth range", "mask.add", cx) {
        select_mask(app, result.first().and_then(active_mask_of), cx);
    }
}

fn add_depth_component(app: &mut FilmlabApp, mask: u32, op: MaskOp, cx: &mut Cx) {
    let Some(component) = masks_of(app, cx).iter().find(|m| m.id == mask).map(|m| m.components.len()) else { return };
    let steps = [
        ("mask.addComponent", json!({"id": mask, "op": op.key(), "kind": CreateKind::LuminanceRange.key()})),
        ("mask.update", json!({"id": mask, "component": component, "shape": subject_plane_shape()})),
    ];
    if run_atomic(app, &steps, &format!("{} depth range", op.key()), "mask.component", cx).is_some() {
        select_mask(app, Some(mask), cx);
    }
}

fn picked_range(range: DepthRange, depth: f64, widen: bool) -> DepthRange {
    let (lo, hi) = ((depth - DEPTH_PICK_SPAN).max(0.0), (depth + DEPTH_PICK_SPAN).min(1.0));
    if widen { DepthRange { lo: range.lo.min(lo), hi: range.hi.max(hi), ..range } } else { DepthRange { lo, hi, ..range } }
}

pub fn pick_depth(app: &mut FilmlabApp, mask: u32, component: usize, at: Pt, widen: bool, cx: &mut Cx) {
    let (job, photo_gen) = {
        let d = app.develop.read(cx);
        (d.render_job(false, Level::Full), d.photo_gen())
    };
    let Some(job) = job else { return };
    let (engine, key) = (job.engine, job.key);
    cx.spawn(async move |this, cx| {
        let sampled = cx.background_spawn(async move { engine.lock().ok()?.depth_sample(&key, at.x, at.y) }).await;
        let _ = this.update(cx, |app, cx| {
            if app.develop.read(cx).photo_gen() != photo_gen {
                return;
            }
            let Some((depth, _)) = sampled else {
                app.tools.masks.error = Some("The depth map isn't ready yet. Try again once depth is estimated.".into());
                cx.notify();
                return;
            };
            let Some(Shape::Depth(range)) = current_shape(app, mask, component, cx) else { return };
            let picked = picked_range(range, f64::from(depth).clamp(0.0, 1.0), widen);
            update_shape(app, mask, component, &Shape::Depth(picked), "Pick depth", cx);
            if !widen {
                app.tools.masks.interaction = Interaction::Adjust;
            }
            flash_selection(app, mask, cx);
        });
    })
    .detach();
}

pub fn delete_mask(app: &mut FilmlabApp, id: u32, cx: &mut Cx) {
    if let Some(result) = run(app, "mask.delete", json!({"id": id}), "Delete mask", "mask.delete", cx) {
        select_mask(app, active_mask_of(&result), cx);
    }
}

pub fn toggle_visible(app: &mut FilmlabApp, id: u32, cx: &mut Cx) {
    run(app, "mask.visible", json!({"id": id}), "Toggle mask", "mask.visible", cx);
}

pub fn invert_mask(app: &mut FilmlabApp, id: u32, cx: &mut Cx) {
    run(app, "mask.invert", json!({"id": id}), "Invert mask", "mask.invert", cx);
}

pub fn rename_mask(app: &mut FilmlabApp, id: u32, name: &str, cx: &mut Cx) {
    let name = name.trim();
    if !name.is_empty() {
        run(app, "mask.rename", json!({"id": id, "name": name}), "Rename mask", "mask.rename", cx);
    }
}

pub fn duplicate_mask(app: &mut FilmlabApp, id: u32, cx: &mut Cx) {
    if let Some(result) = run(app, "mask.duplicate", json!({"id": id}), "Duplicate mask", "mask.duplicate", cx) {
        select_mask(app, active_mask_of(&result), cx);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ComponentAction {
    Invert,
    Delete,
    Op(MaskOp),
}

pub fn edit_component(app: &mut FilmlabApp, id: u32, component: usize, action: ComponentAction, cx: &mut Cx) {
    let (name, op) = match action {
        ComponentAction::Invert => ("invert", None),
        ComponentAction::Delete => ("delete", None),
        ComponentAction::Op(op) => ("op", Some(op)),
    };
    let mut params = json!({"id": id, "component": component, "action": name});
    if let Some(op) = op {
        params["op"] = json!(op.key());
    }
    let result = run(app, "mask.component", params, &format!("{name} component"), "mask.component", cx);
    if let (Some(result), ComponentAction::Delete) = (result, action) {
        select_mask(app, active_mask_of(&result), cx);
    }
}

pub fn set_adjust(app: &mut FilmlabApp, id: u32, field: &str, value: f64, label: &str, cx: &mut Cx) {
    run(app, "mask.adjust", json!({"id": id, "values": {field: value}}), label, &format!("mask.adjust:{id}:{field}"), cx);
}

pub fn set_refine(app: &mut FilmlabApp, id: u32, value: f64, cx: &mut Cx) {
    run(app, "mask.refine", json!({"id": id, "value": value}), &format!("Refine edges {}", value.round()), &format!("mask.refine:{id}"), cx);
}

pub fn update_shape(app: &mut FilmlabApp, id: u32, component: usize, shape: &Shape, label: &str, cx: &mut Cx) {
    run(app, "mask.update", json!({"id": id, "component": component, "shape": shape.params()}), label, &format!("mask.shape:{id}:{component}"), cx);
}

pub fn paint_stroke(app: &mut FilmlabApp, mask: Option<u32>, points: &[Pt], erase: bool, connect: bool, cx: &mut Cx) {
    let brush = app.tools.masks.brush;
    let mut params = json!({
        "points": points.iter().map(|p| [p.x, p.y]).collect::<Vec<_>>(),
        "size": brush.size,
        "feather": brush.feather,
        "flow": brush.flow,
        "erase": erase,
        "autoMask": brush.auto_mask,
        "connect": connect,
    });
    if let Some(id) = mask {
        params["id"] = json!(id);
    }
    let label = if erase { "Erase brush stroke" } else { "Brush stroke" };
    if let Some(result) = run(app, "mask.brushStroke", params, label, "mask.brush", cx) {
        let created = active_mask_of(&result);
        select_mask(app, created, cx);
        app.tools.masks.interaction = Interaction::Paint(created);
    }
}

pub fn sample_color(app: &mut FilmlabApp, mask: u32, at: Pt, add: bool, cx: &mut Cx) {
    let params = json!({"id": mask, "x": at.x, "y": at.y, "add": add});
    run(app, "mask.sampleColor", params, "Pick color", &format!("mask.{mask}.sample"), cx);
}

pub fn current_shape(app: &FilmlabApp, id: u32, component: usize, cx: &Cx) -> Option<Shape> {
    let masks = super::model::masks_of(app, cx);
    masks.iter().find(|mask| mask.id == id)?.components.get(component).map(|c| c.shape.clone())
}
