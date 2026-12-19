use gpui_kit::*;
use serde_json::Value;

use super::adjust::{mask_adjust, radial_controls, refine_control};
use super::brush_panel::brush_controls;
use super::commands::{cancel_describe, choose_object_scope, submit_describe};
use super::components::component_list;
use super::create::{core_tool_row, portrait_row, suggested_row};
use super::list::mask_list;
use super::model::masks_of;
use super::portrait::probe_people;
use super::state::{DescribePrompt, Interaction, OverlayMode};
use super::widgets::{folder, pressable};
use crate::masks::visualize::{DEFAULT_OVERLAY_COLOR, MaskInspectView};
use crate::ui::app::FilmlabApp;
use crate::ui::controls::Segmented;
use crate::ui::theme;

fn inspect(view: MaskInspectView, id: u32, opacity: u8) -> Option<Value> {
    Some(view.to_engine_overlay(Some(id), DEFAULT_OVERLAY_COLOR, opacity))
}

fn overlay_request(app: &FilmlabApp, active: Option<u32>, dragging: bool) -> Option<Value> {
    if dragging {
        return None;
    }
    let state = &app.tools.masks;
    if matches!(state.interaction, Interaction::Pick | Interaction::PickDepth(..)) {
        return None;
    }
    if state.luma_map
        && let Some(id) = state.hovered.or(active)
    {
        return inspect(MaskInspectView::RubylithBw, id, 50);
    }
    if let Some(id) = state.hovered {
        return inspect(MaskInspectView::Contour, id, 22);
    }
    let target = active?;
    if state.engaged {
        return inspect(MaskInspectView::Rubylith, target, 45);
    }
    if state.flash_mask == Some(target) {
        return inspect(MaskInspectView::Contour, target, 28);
    }
    if matches!(state.interaction, Interaction::Object(_)) {
        return inspect(MaskInspectView::Contour, target, 14);
    }
    let mode = state.overlay_mode;
    inspect(mode.inspect_view()?, target, mode.opacity())
}

fn overlay_pill(mode: OverlayMode, current: OverlayMode, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let active = mode == current;
    pressable(SharedString::from(format!("masks-overlay-{}", mode.label())))
        .flex_1()
        .h(px(26.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .bg(if active { theme::fill() } else { theme::surface() })
        .text_color(if active { theme::primary() } else { theme::label() })
        .hover(|s| s.bg(if active { theme::fill() } else { theme::surface_hover() }).text_color(theme::primary()))
        .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
            app.tools.masks.overlay_mode = mode;
            app.tools.masks.flash_mask = None;
            cx.notify();
        }))
        .child(mode.label())
        .into_any_element()
}

fn overlay_picker(current: OverlayMode, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let rows: Vec<AnyElement> = OverlayMode::ALL
        .chunks(3)
        .map(|modes| div().flex().gap(px(4.)).children(modes.iter().map(|m| overlay_pill(*m, current, cx))).into_any_element())
        .collect();
    div()
        .pt(px(2.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(11.))
                .text_color(theme::tertiary())
                .child(div().font_weight(FontWeight::MEDIUM).child("Overlay"))
                .child("O cycles"),
        )
        .children(rows)
        .into_any_element()
}

fn sync_overlay(app: &FilmlabApp, active: Option<u32>, cx: &mut Context<FilmlabApp>) {
    let dragging = app.develop.read(cx).is_dragging();
    let wanted = overlay_request(app, active, dragging);
    if app.develop.read(cx).overlay != wanted {
        app.develop.update(cx, |d, dcx| d.set_overlay(wanted, dcx));
    }
}

fn describe_key(app: &mut FilmlabApp, event: &KeyDownEvent, cx: &mut Context<FilmlabApp>) {
    let keystroke = &event.keystroke;
    cx.stop_propagation();
    match keystroke.key.as_str() {
        "enter" => return submit_describe(app, cx),
        "escape" => return cancel_describe(app, cx),
        _ => {}
    }
    let Some(prompt) = app.tools.masks.describe.as_mut() else { return };
    if keystroke.key == "backspace" {
        prompt.draft.pop();
    } else if !keystroke.modifiers.platform
        && !keystroke.modifiers.control
        && let Some(typed) = &keystroke.key_char
    {
        prompt.draft.push_str(typed);
    }
    cx.notify();
}

fn describe_bar(prompt: &DescribePrompt, placeholder_text: String, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let empty = prompt.draft.is_empty();
    let focus = prompt.focus.clone();
    div()
        .mt(px(4.))
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .id("masks-describe-input")
                .key_context("MaskDescribe")
                .track_focus(&prompt.focus)
                .on_key_down(cx.listener(|app, event: &KeyDownEvent, _, cx| describe_key(app, event, cx)))
                .on_mouse_down(MouseButton::Left, cx.listener(move |_, _, window, cx| {
                    window.focus(&focus, cx);
                    cx.stop_propagation();
                }))
                .flex_1()
                .min_w_0()
                .h(px(28.))
                .px(px(8.))
                .flex()
                .items_center()
                .rounded(px(theme::RADIUS))
                .bg(theme::fill_active())
                .text_size(px(12.))
                .text_color(if empty { theme::tertiary() } else { theme::primary() })
                .child(div().min_w_0().truncate().child(if empty { placeholder_text } else { prompt.draft.clone() }))
                .child(div().ml(px(1.)).w(px(1.)).h(px(13.)).bg(theme::primary())),
        )
        .child(
            pressable("masks-describe-go")
                .h(px(28.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(theme::RADIUS))
                .bg(theme::fill())
                .hover(|s| s.bg(theme::fill_active()))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::primary())
                .on_click(cx.listener(|app, _: &ClickEvent, _, cx| submit_describe(app, cx)))
                .child("Select"),
        )
        .into_any_element()
}

pub fn panel(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let (photo, open, placeholder) = {
        let d = app.develop.read(cx);
        let sem = d.current_semantics();
        (d.photo_id.clone(), d.settings.is_some(), crate::semantics::sam3::describe_placeholder(sem.as_deref()))
    };
    if !open {
        return div().p_4().text_size(px(12.)).text_color(theme::tertiary()).child("Open a photo to develop it.").into_any_element();
    }
    let masks = masks_of(app, cx);
    let active = app.tools.masks.active_for(photo.as_ref()).filter(|id| masks.iter().any(|m| m.id == *id));
    sync_overlay(app, active, cx);
    probe_people(app, cx);
    let app: &FilmlabApp = app;
    let mask = masks.iter().find(|m| Some(m.id) == active);
    let painting = matches!(app.tools.masks.interaction, Interaction::Paint(_));
    let selecting_object = matches!(app.tools.masks.interaction, Interaction::Object(_));
    let mode = app.tools.masks.overlay_mode;
    let me = cx.entity();
    let mut sections = vec![
        folder("masks-create", "Create", true, false, cx, app, |cx| {
            let mut rows = Vec::new();
            if let Some(suggested) = suggested_row(app, cx) {
                rows.push(suggested);
            }
            if let Some(portrait) = portrait_row(app, cx) {
                rows.push(portrait);
            }
            rows.push(core_tool_row(app, cx));
            if let Some(prompt) = &app.tools.masks.describe {
                rows.push(describe_bar(prompt, placeholder.clone(), cx));
            } else if selecting_object {
                rows.push(
                    div()
                        .pt(px(2.))
                        .text_size(px(11.))
                        .text_color(theme::tertiary())
                        .child("Click or drag box · ⌥-click excludes · Esc done")
                        .into_any_element(),
                );
            }
            if let Some(cands) = app.tools.masks.object_candidates.as_ref()
                && Some(cands.mask_id) == active
                && cands.items.len() >= 2
            {
                let labels = ["Part", "Whole", "Broad"];
                let items: Vec<(SharedString, bool)> = (0..cands.items.len())
                    .map(|i| (SharedString::from(labels.get(i).copied().unwrap_or("Alt")), i == cands.selected))
                    .collect();
                let me_scope = me.clone();
                rows.push(
                    Segmented::new("masks-object-scope", items, move |i, _, cx| {
                        me_scope.update(cx, |app, cx| choose_object_scope(app, i, cx));
                    })
                    .label("Scope (1–3)")
                    .into_any_element(),
                );
            }
            if let Some(busy) = &app.tools.masks.sam_busy {
                rows.push(div().pt(px(2.)).text_size(px(11.)).text_color(theme::secondary()).child(busy.clone()).into_any_element());
            }
            rows
        }),
        folder("masks-list", "Masks", true, false, cx, app, |cx| {
            let mut rows = mask_list(app, &masks, active, cx);
            rows.push(overlay_picker(mode, cx));
            rows
        }),
    ];
    if let Some(mask) = mask {
        sections.push(folder("masks-selection", "Selection", true, false, cx, app, |cx| {
            let mut rows = component_list(app, mask, window, cx);
            rows.extend(radial_controls(mask, cx));
            rows.push(refine_control(mask, cx));
            rows
        }));
    }
    if painting {
        sections.push(folder("masks-brush", "Brush", true, false, cx, app, |cx| brush_controls(app, cx)));
    }
    if let Some(mask) = mask {
        sections.push(folder("masks-adjust", "Adjustments", true, false, cx, app, |cx| mask_adjust(app, mask, cx)));
    }
    let count = sections.len();
    let mut body: Vec<AnyElement> = Vec::new();
    for (i, section) in sections.into_iter().enumerate() {
        body.push(section);
        if i + 1 < count {
            body.push(div().h(px(1.)).bg(theme::divider()).into_any_element());
        }
    }
    let error = app.tools.masks.error.clone();
    div()
        .id("masks-scroll")
        .size_full()
        .overflow_y_scroll()
        .px(px(12.))
        .pt(px(12.))
        .pb(px(8.))
        .flex()
        .flex_col()
        .child(div().h(px(28.)).flex().items_center().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::focus()).child("Masks"))
        .children(error.map(|message| div().py(px(6.)).text_size(px(12.)).text_color(theme::danger()).child(message)))
        .children(body)
        .into_any_element()
}
