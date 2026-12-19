use gpui_kit::*;

use super::commands::{ComponentAction, add_component, edit_component};
use super::model::{CreateKind, Mask, MaskOp};
use super::range::range_controls;
use super::widgets::{MenuButton, icon_button, on_index, on_press, pressable};
use crate::ui::app::FilmlabApp;
use crate::ui::theme;

const LIMIT_KINDS: [CreateKind; 8] = [
    CreateKind::LuminanceRange,
    CreateKind::ColorRange,
    CreateKind::DepthRange,
    CreateKind::Linear,
    CreateKind::Radial,
    CreateKind::Brush,
    CreateKind::Object,
    CreateKind::Prompt,
];

fn op_cell(mask: &Mask, index: usize, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let id = mask.id;
    let op = mask.components[index].op;
    if index == 0 {
        return div()
            .size(px(24.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::tertiary())
            .child(MaskOp::Add.sign())
            .into_any_element();
    }
    let entries = MaskOp::ALL.iter().map(|op| op.label().to_string()).collect();
    MenuButton::new(
        SharedString::from(format!("masks-op-{id}-{index}")),
        op.sign(),
        entries,
        on_index(cx, move |app, pick, cx| edit_component(app, id, index, ComponentAction::Op(MaskOp::ALL[pick]), cx)),
    )
    .into_any_element()
}

fn component_row(mask: &Mask, index: usize, window: &mut Window, app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let id = mask.id;
    let component = &mask.components[index];
    let name = mask.component_name(index);
    let head = div()
        .h(px(32.))
        .w_full()
        .pl(px(4.))
        .pr(px(4.))
        .flex()
        .items_center()
        .gap(px(6.))
        .rounded(px(theme::RADIUS))
        .bg(theme::surface())
        .child(op_cell(mask, index, cx))
        .child(div().flex_1().min_w_0().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(name))
        .child(icon_button(
            SharedString::from(format!("masks-cinvert-{id}-{index}")),
            "contrast",
            component.invert,
            on_press(cx, move |app, _, cx| edit_component(app, id, index, ComponentAction::Invert, cx)),
        ))
        .child(icon_button(
            SharedString::from(format!("masks-cdelete-{id}-{index}")),
            "delete02",
            false,
            on_press(cx, move |app, _, cx| edit_component(app, id, index, ComponentAction::Delete, cx)),
        ));
    let ranges = range_controls(app, id, index, &component.shape, window, cx);
    div().flex().flex_col().gap(px(theme::GAP)).child(head).children(ranges).into_any_element()
}

fn refine_pill(id: &'static str, label: &'static str, on_click: impl Fn(&mut FilmlabApp, &ClickEvent, &mut Window, &mut Context<FilmlabApp>) + 'static, cx: &mut Context<FilmlabApp>) -> AnyElement {
    pressable(id)
        .h(px(26.))
        .px(px(8.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(theme::RADIUS))
        .bg(theme::surface())
        .hover(|s| s.bg(theme::surface_hover()))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::primary())
        .on_click(cx.listener(on_click))
        .child(label)
        .into_any_element()
}

pub fn component_list(app: &FilmlabApp, mask: &Mask, window: &mut Window, cx: &mut Context<FilmlabApp>) -> Vec<AnyElement> {
    let id = mask.id;
    let mut rows: Vec<AnyElement> = (0..mask.components.len()).map(|index| component_row(mask, index, window, app, cx)).collect();
    let limit_entries: Vec<String> = LIMIT_KINDS.iter().map(|k| k.label().to_string()).collect();
    let bar = div()
        .flex()
        .flex_wrap()
        .gap(px(5.))
        .child(refine_pill("masks-ref-add-click", "+ Click", move |app, _, _, cx| add_component(app, id, MaskOp::Add, CreateKind::Object, cx), cx))
        .child(refine_pill("masks-ref-sub-click", "− Click", move |app, _, _, cx| add_component(app, id, MaskOp::Subtract, CreateKind::Object, cx), cx))
        .child(refine_pill("masks-ref-add-brush", "+ Brush", move |app, _, _, cx| {
            app.tools.masks.brush.erase = false;
            app.tools.masks.brush.auto_mask = true;
            add_component(app, id, MaskOp::Add, CreateKind::Brush, cx);
        }, cx))
        .child(refine_pill("masks-ref-sub-brush", "− Brush", move |app, _, _, cx| {
            app.tools.masks.brush.erase = false;
            app.tools.masks.brush.auto_mask = true;
            add_component(app, id, MaskOp::Subtract, CreateKind::Brush, cx);
        }, cx))
        .child(
            MenuButton::new(
                SharedString::from(format!("masks-limit-{id}")),
                "Limit by ▾",
                limit_entries,
                on_index(cx, move |app, pick, cx| add_component(app, id, MaskOp::Intersect, LIMIT_KINDS[pick], cx)),
            )
            .wide(),
        )
        .into_any_element();
    rows.push(bar);
    rows
}
