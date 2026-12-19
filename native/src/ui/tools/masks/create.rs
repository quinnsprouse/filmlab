use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::commands::{add_mask, apply_target};
use super::model::{CreateKind, MaskOp};
use super::portrait::{apply_portrait, chosen_person, people_count, portrait_present};
use super::state::Interaction;
use super::widgets::{glyph, pressable};
use crate::masks::segment::PortraitPart;
use crate::semantics::sam3::{self, MaskTarget};
use crate::ui::app::FilmlabApp;
use crate::ui::theme;

const GEOMETRIC_TOOLS: [CreateKind; 6] = [
    CreateKind::Brush,
    CreateKind::Linear,
    CreateKind::Radial,
    CreateKind::LuminanceRange,
    CreateKind::ColorRange,
    CreateKind::DepthRange,
];

fn caption(text: &'static str) -> Div {
    div().text_size(px(11.)).font_weight(FontWeight::MEDIUM).text_color(theme::tertiary()).child(text)
}

fn chip(target: MaskTarget, cx: &mut Context<FilmlabApp>) -> AnyElement {
    pressable(SharedString::from(format!("masks-suggest-{}", target.key)))
        .h(px(28.))
        .px(px(11.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(999.))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::outline())
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::primary())
        .hover(|s| s.bg(theme::surface_hover()))
        .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| apply_target(app, target, None, cx)))
        .child(target.label)
        .into_any_element()
}

pub fn suggested_row(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> Option<AnyElement> {
    if !sam3::available() {
        return None;
    }
    let targets = app.develop.read(cx).suggested_mask_targets();
    let chips: Vec<AnyElement> = if targets.is_empty() {
        ["Subject", "Sky", "Background"]
            .into_iter()
            .filter_map(sam3::target_by_key)
            .map(|t| chip(t, cx))
            .collect()
    } else {
        targets.into_iter().map(|t| chip(t, cx)).collect()
    };
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(caption("For this photo"))
            .child(div().flex().flex_wrap().items_center().gap(px(6.)).children(chips))
            .into_any_element(),
    )
}

fn person_pill(label: SharedString, person: Option<usize>, chosen: Option<usize>, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let active = person == chosen;
    pressable(SharedString::from(format!("masks-person-{}", person.map_or(0, |index| index + 1))))
        .h(px(24.))
        .min_w(px(36.))
        .px(px(9.))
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
            app.tools.masks.selected_person = person;
            cx.notify();
        }))
        .on_hover(cx.listener(move |app, hovered: &bool, _, cx| {
            let pill = &mut app.tools.masks.hover.pill;
            if *hovered {
                *pill = person;
            } else if *pill == person {
                *pill = None;
            }
            cx.notify();
        }))
        .child(label)
        .into_any_element()
}

fn part_chip(part: PortraitPart, busy: Option<PortraitPart>, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let running = busy == Some(part);
    pressable(SharedString::from(format!("masks-portrait-{}", part.key())))
        .h(px(26.))
        .px(px(10.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(999.))
        .border_1()
        .border_color(if running { theme::focus() } else { theme::outline() })
        .bg(if running { theme::fill_active() } else { theme::surface() })
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if running { theme::focus() } else { theme::primary() })
        .when(busy.is_some() && !running, |chip| chip.opacity(0.55))
        .hover(|s| s.bg(theme::surface_hover()))
        .on_click(cx.listener(move |app, event: &ClickEvent, _, cx| {
            let held = event.modifiers();
            let op = if held.alt {
                Some(MaskOp::Subtract)
            } else if held.shift {
                Some(MaskOp::Add)
            } else {
                None
            };
            apply_portrait(app, part, op, cx);
        }))
        .child(if running { SharedString::from(format!("{}…", part.label())) } else { SharedString::from(part.label()) })
        .into_any_element()
}

pub fn portrait_row(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> Option<AnyElement> {
    let photo = app.develop.read(cx).photo_id.clone();
    let state = &app.tools.masks;
    let people = people_count(state, photo.as_ref());
    if people == 0 && !portrait_present(app, cx) {
        return None;
    }
    let chosen = chosen_person(state, photo.as_ref());
    let busy = state.portrait_busy;
    let heading = div()
        .flex()
        .items_center()
        .justify_between()
        .child(caption("Portrait"))
        .child(div().text_size(px(11.)).text_color(theme::tertiary()).child("⇧ adds · ⌥ subtracts"));
    let scope = (people >= 2).then(|| {
        let mut pills = vec![person_pill("All".into(), None, chosen, cx)];
        pills.extend((0..people).map(|index| person_pill(format!("P{}", index + 1).into(), Some(index), chosen, cx)));
        div().flex().flex_wrap().gap(px(4.)).children(pills)
    });
    let chips: Vec<AnyElement> = PortraitPart::UI_CHIPS.into_iter().map(|part| part_chip(part, busy, cx)).collect();
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(heading)
            .children(scope)
            .child(div().flex().flex_wrap().items_center().gap(px(6.)).children(chips))
            .into_any_element(),
    )
}

pub fn core_tool_row(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let obj_active = matches!(app.tools.masks.interaction, Interaction::Object(_));
    let desc_active = app.tools.masks.interaction == Interaction::Describe;
    let brush_active = matches!(app.tools.masks.interaction, Interaction::Paint(_));
    let labeled = |kind: CreateKind, active: bool, cx: &mut Context<FilmlabApp>| {
        pressable(SharedString::from(format!("masks-create-{}", kind.key())))
            .flex_1()
            .h(px(32.))
            .px(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(5.))
            .rounded(px(theme::RADIUS))
            .bg(if active { theme::fill_active() } else { theme::surface() })
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if active { theme::focus() } else { theme::primary() })
            .hover(|s| s.bg(if active { theme::fill_active() } else { theme::surface_hover() }))
            .on_click(cx.listener(move |app, _: &ClickEvent, window, cx| add_mask(app, kind, Some(window), cx)))
            .child(glyph(kind.icon(), 14., if active { theme::focus() } else { theme::primary() }))
            .child(kind.short())
    };
    let icons = GEOMETRIC_TOOLS.map(|kind| {
        let active = kind == CreateKind::Brush && brush_active;
        pressable(SharedString::from(format!("masks-create-{}", kind.key())))
            .flex_1()
            .h(px(30.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(theme::RADIUS))
            .bg(if active { theme::fill_active() } else { theme::surface() })
            .hover(|s| s.bg(if active { theme::fill_active() } else { theme::surface_hover() }))
            .on_click(cx.listener(move |app, _: &ClickEvent, window, cx| add_mask(app, kind, Some(window), cx)))
            .child(glyph(kind.icon(), 15., if active { theme::focus() } else { theme::primary() }))
    });
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .gap(px(6.))
                .child(labeled(CreateKind::Object, obj_active, cx))
                .child(labeled(CreateKind::Prompt, desc_active, cx)),
        )
        .child(div().flex().gap(px(5.)).children(icons))
        .into_any_element()
}
