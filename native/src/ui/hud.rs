use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::app::FilmlabApp;
use super::theme;

const HUD_DURATION: Duration = Duration::from_millis(1600);

#[derive(Clone)]
pub enum HudAction {
    UndoBatch,
    UndoTrash,
    ChooseCopyGroups,
}

impl HudAction {
    fn label(&self) -> &'static str {
        match self {
            HudAction::UndoBatch | HudAction::UndoTrash => "Undo",
            HudAction::ChooseCopyGroups => "Choose…",
        }
    }
}

pub struct HudNotice {
    pub text: String,
    pub action: Option<HudAction>,
    pub seq: u64,
}

#[derive(Default)]
pub struct HudState {
    pub current: Option<HudNotice>,
    seq: u64,
    timer: Option<Task<()>>,
}

impl HudState {
    pub fn show(&mut self, text: impl Into<String>, action: Option<HudAction>, cx: &mut Context<FilmlabApp>) {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let wait = if action.is_some() { Duration::from_millis(3200) } else { HUD_DURATION };
        self.current = Some(HudNotice { text: text.into(), action, seq });
        self.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |app, cx| {
                if app.hud.current.as_ref().is_some_and(|n| n.seq == seq) {
                    app.hud.current = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn dismiss(&mut self) {
        self.current = None;
        self.timer = None;
    }
}

pub fn capsule(app: &FilmlabApp, bottom_inset: f32, cx: &mut Context<FilmlabApp>) -> Option<AnyElement> {
    let notice = app.hud.current.as_ref()?;
    let me = cx.entity();
    let action = notice.action.clone();
    Some(
        div()
            .id("hud-capsule")
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(bottom_inset))
            .flex()
            .justify_center()
            .child(
                div()
                    .px(px(14.))
                    .py(px(7.))
                    .rounded_full()
                    .bg(theme::sheet_bg())
                    .border_1()
                    .border_color(theme::outline())
                    .shadow_md()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::primary())
                    .child(notice.text.clone())
                    .when_some(action, |d, act| {
                        let label = act.label();
                        d.child(
                            div()
                                .id("hud-action")
                                .px(px(8.))
                                .py(px(2.))
                                .rounded_full()
                                .bg(theme::fill())
                                .hover(|s| s.bg(theme::fill_active()))
                                .text_color(theme::accent())
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, window, cx| {
                                    let act = act.clone();
                                    me.update(cx, |app, cx| app.run_hud_action(act, window, cx));
                                })
                                .child(label),
                        )
                    }),
            )
            .into_any_element(),
    )
}
