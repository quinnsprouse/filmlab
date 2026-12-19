use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::theme;
use crate::menu::{self, Entry, MenuEvent};

pub type OnPick = Rc<dyn Fn(usize, &mut Window, &mut App)>;
pub type OnHover = Rc<dyn Fn(Option<usize>, &mut Window, &mut App)>;
type OnToggle = Rc<dyn Fn(bool, &mut Window, &mut App)>;

fn row(id: impl Into<ElementId>) -> Stateful<Div> {
    div().id(id).h(px(theme::ROW)).w_full().px(px(10.)).flex().items_center().justify_between().gap(px(8.)).rounded(px(theme::RADIUS)).bg(theme::surface()).text_size(px(13.)).font_weight(FontWeight::MEDIUM)
}

#[derive(Clone, Default)]
pub struct Placed(Rc<RefCell<HashMap<SharedString, Bounds<Pixels>>>>);

impl Placed {
    pub fn get(&self, id: &str) -> Option<Bounds<Pixels>> {
        self.0.borrow().get(id).copied()
    }

    pub fn record(&self, id: impl Into<SharedString>) -> impl IntoElement {
        let (placed, id) = (self.0.clone(), id.into());
        canvas(
            move |bounds, _, _| {
                placed.borrow_mut().insert(id, bounds);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
    }
}

pub fn header(title: impl Into<SharedString>) -> impl IntoElement {
    div().h(px(28.)).flex().items_center().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::tertiary()).child(title.into())
}

#[derive(IntoElement)]
pub struct Segmented {
    id: ElementId,
    label: Option<SharedString>,
    options: Vec<(SharedString, bool)>,
    on_pick: OnPick,
}

impl Segmented {
    pub fn new(id: impl Into<ElementId>, options: Vec<(SharedString, bool)>, on_pick: impl Fn(usize, &mut Window, &mut App) + 'static) -> Self {
        Segmented { id: id.into(), label: None, options, on_pick: Rc::new(on_pick) }
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
}

impl RenderOnce for Segmented {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let id = self.id.clone();
        let buttons = self.options.into_iter().enumerate().map(move |(i, (label, active))| {
            let pick = self.on_pick.clone();
            div()
                .id(ElementId::NamedChild(Arc::new(id.clone()), format!("{i}").into()))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(6.))
                .text_color(if active { theme::primary() } else { theme::label() })
                .when(active, |d| d.bg(theme::fill()))
                .when(!active, |d| d.cursor_pointer().hover(|s| s.text_color(theme::primary())))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| pick(i, window, cx))
                .child(label)
        });
        row(ElementId::NamedChild(Arc::new(self.id.clone()), "row".into()))
            .pr(px(3.))
            .child(div().text_color(theme::label()).child(self.label.unwrap_or_default()))
            .child(div().flex().items_center().gap(px(1.)).children(buttons))
    }
}

#[derive(IntoElement)]
pub struct Toggle {
    id: ElementId,
    label: SharedString,
    on: bool,
    on_change: OnToggle,
}

impl Toggle {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, on: bool, on_change: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        Toggle { id: id.into(), label: label.into(), on, on_change: Rc::new(on_change) }
    }
}

impl RenderOnce for Toggle {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let (on, change) = (self.on, self.on_change.clone());
        row(self.id)
            .cursor_pointer()
            .hover(|s| s.bg(theme::surface_hover()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| change(!on, window, cx))
            .child(div().text_color(if on { theme::primary() } else { theme::label() }).child(self.label))
            .child(
                div()
                    .relative()
                    .w(px(36.))
                    .h(px(20.))
                    .rounded(px(10.))
                    .bg(if on { theme::fill_active() } else { theme::fill() })
                    .child(div().absolute().top(px(2.)).left(px(if on { 18. } else { 2. })).size(px(16.)).rounded(px(8.)).bg(theme::thumb())),
            )
    }
}

#[derive(IntoElement)]
pub struct Picker {
    id: ElementId,
    label: SharedString,
    value: SharedString,
    items: Rc<dyn Fn() -> Vec<Entry>>,
    on_pick: OnPick,
    on_hover: Option<OnHover>,
}

impl Picker {
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        value: impl Into<SharedString>,
        items: impl Fn() -> Vec<Entry> + 'static,
        on_pick: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        Picker { id: id.into(), label: label.into(), value: value.into(), items: Rc::new(items), on_pick: Rc::new(on_pick), on_hover: None }
    }

    pub fn on_hover(mut self, on_hover: impl Fn(Option<usize>, &mut Window, &mut App) + 'static) -> Self {
        self.on_hover = Some(Rc::new(on_hover));
        self
    }
}

async fn follow_highlights(mut events: mpsc::UnboundedReceiver<MenuEvent>, entries: Vec<usize>, hover: OnHover, pick: OnPick, window: AnyWindowHandle, cx: &mut AsyncApp) {
    let entry = |k: Option<usize>| k.and_then(|k| entries.get(k).copied());
    let mut previewed = None;
    while let Some(event) = events.next().await {
        match event {
            MenuEvent::Highlighted(k) => {
                let over = entry(k);
                if std::mem::replace(&mut previewed, over) != over {
                    let _ = cx.update_window(window, |_, window, cx| hover(over, window, cx));
                }
            }
            MenuEvent::Closed(k) => {
                let _ = cx.update_window(window, |_, window, cx| {
                    if let Some(i) = entry(k) {
                        pick(i, window, cx);
                    }
                    hover(None, window, cx);
                });
                return;
            }
        }
    }
}

impl RenderOnce for Picker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let bounds = window.use_keyed_state(ElementId::NamedChild(Arc::new(self.id.clone()), "bounds".into()), cx, |_, _| Bounds::<Pixels>::default());
        let record = bounds.clone();
        let (items, pick, hover) = (self.items.clone(), self.on_pick.clone(), self.on_hover.clone());
        row(self.id)
            .relative()
            .cursor_pointer()
            .hover(|s| s.bg(theme::surface_hover()))
            .child(canvas(move |b, _, cx| record.update(cx, |s, _| *s = b), |_, _, _, _| {}).absolute().size_full())
            .child(div().flex_none().text_color(theme::label()).child(self.label))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().min_w_0().truncate().text_color(theme::primary()).child(self.value))
                    .child(div().flex_none().opacity(0.7).child(super::icon::icon("arrow-down01", px(13.)))),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                let anchor = *bounds.read(cx);
                let entries = items();
                let map: Vec<usize> = entries.iter().enumerate().filter(|(_, e)| matches!(e, Entry::Item { .. })).map(|(i, _)| i).collect();
                let pick = pick.clone();
                let handle = window.window_handle();
                if let Some(hover) = hover.clone() {
                    let events = menu::popup_previewing(window, anchor, entries);
                    cx.spawn(async move |cx| follow_highlights(events, map, hover, pick, handle, cx).await).detach();
                    return;
                }
                let rx = menu::popup(window, anchor, entries);
                cx.spawn(async move |cx| {
                    if let Ok(Some(k)) = rx.await
                        && let Some(&i) = map.get(k)
                    {
                        let _ = cx.update_window(handle, |_, window, cx| pick(i, window, cx));
                    }
                })
                .detach();
            })
    }
}
