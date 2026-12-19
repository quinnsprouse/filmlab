use filmlab_engine::develop::Upright;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::json;

use super::aspect::{OPTIONS, aspect_name, aspect_value};
use super::geometry::read_crop;
use super::{Entry, cancel, commands, custom, finish};
use crate::ui::app::FilmlabApp;
use crate::ui::controls::{Picker, Segmented, Toggle, header};
use crate::ui::slider::ParamSlider;
use crate::ui::theme;

type Action = fn(&mut FilmlabApp, &mut Context<FilmlabApp>);

fn button(id: &'static str, label: &'static str, action: Action, cx: &mut Context<FilmlabApp>) -> Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .h(px(theme::ROW))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(theme::RADIUS))
        .bg(theme::surface())
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::label())
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::primary()))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |app, _, _, cx| {
            action(app, cx);
            cx.notify();
        }))
        .child(label)
}

fn pair(a: impl IntoElement, b: impl IntoElement) -> Div {
    div().flex().gap(px(theme::GAP)).child(a).child(b)
}

fn show(app: &mut FilmlabApp, error: Option<String>) {
    app.tools.crop.error = error;
}

fn orient(kind: &'static str, label: &'static str, app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    let error = commands::orient(app, kind, label, cx);
    show(app, error);
}

fn choose_aspect(app: &mut FilmlabApp, value: &str, cx: &mut Context<FilmlabApp>) {
    app.tools.crop.custom = value == "custom";
    if value != "custom" {
        let error = commands::set_aspect(app, value, &format!("Crop {}", aspect_name(value)), cx);
        show(app, error);
    }
}

fn change_angle(app: &mut FilmlabApp, angle: f64, cx: &mut Context<FilmlabApp>) {
    // why: the slider reports a double-click reset as a plain change to 0, so the capture handler on its wrapper flags it
    if angle == 0.0 && std::mem::take(&mut app.tools.crop.angle_reset) {
        commands::reset_angle(app, cx);
    } else {
        app.tools.crop.angle_reset = false;
        commands::set_angle(app, angle, cx);
    }
}

fn key_down(app: &mut FilmlabApp, entry: &Entry, event: &KeyDownEvent, window: &Window, cx: &mut Context<FilmlabApp>) {
    let m = event.keystroke.modifiers;
    if m.platform || m.control || m.alt || custom::typing(app, window, cx) {
        return;
    }
    match event.keystroke.key.as_str() {
        "escape" => cancel(app, entry, cx),
        "enter" => finish(app, cx),
        "x" if !m.shift => {
            let error = commands::rotate_aspect(app, cx);
            show(app, error);
            cx.notify();
        }
        _ => {}
    }
}

fn keys(entry: Entity<Entry>, cx: &mut Context<FilmlabApp>) -> impl IntoElement {
    let me = cx.entity();
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let (me, entry) = (me.clone(), entry.clone());
            window.on_key_event(move |event: &KeyDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    let entry = entry.read(cx).clone();
                    me.update(cx, |app, cx| key_down(app, &entry, event, window, cx));
                }
            });
        },
    )
    .absolute()
    .size_0()
}

fn transform_section(app: &FilmlabApp, settings: &crate::settings::Settings, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let geo = &settings.geometry;
    let me = cx.entity();
    let d = app.develop.clone();
    let modes = [
        (Upright::Off, "off", "Off"),
        (Upright::Auto, "auto", "Auto"),
        (Upright::Level, "level", "Level"),
        (Upright::Vertical, "vertical", "Vert"),
        (Upright::Full, "full", "Full"),
        (Upright::Guided, "guided", "Guide"),
    ];
    let values = app.develop.read(cx).control_values();
    let geo_slider = |id: &'static str, label: &'static str, min: f64, max: f64, fallback: f64, step: f64, decimals: usize| {
        let d = d.clone();
        let val = values.get(id).copied().unwrap_or(fallback);
        ParamSlider::new(id, label, val, min, max)
            .step(step)
            .decimals(decimals)
            .fallback(fallback)
            .on_change(move |v, _, cx| {
                d.update(cx, |d, cx| d.edit_controls(&[(id, v)], &format!("{label} {v:.decimals$}"), cx));
            })
            .into_any_element()
    };
    let me_mode = me.clone();
    let drawing = app.tools.crop.guided_drawing;
    let guide_count = geo.guides.len();
    let d_constrain = d.clone();
    let d_clear = d.clone();
    let d_reset = d.clone();
    let me_draw = me.clone();
    div()
        .flex()
        .flex_col()
        .gap(px(theme::GAP))
        .child(header("Transform"))
        .child(
            Segmented::new(
                "upright-mode",
                modes.iter().map(|(u, _, l)| (SharedString::from(*l), *u == geo.upright)).collect(),
                move |i, _, cx| {
                    let Some((u, mode_str, name)) = modes.get(i).copied() else { return };
                    me_mode.update(cx, |app, cx| {
                        app.tools.crop.guided_drawing = u == Upright::Guided;
                        if u == Upright::Off {
                            app.develop.update(cx, |d, cx| {
                                d.command("geometry.upright", json!({"mode": "off"}), "Upright off", "geometry.upright", cx);
                            });
                        } else if u == Upright::Guided {
                            app.show_hud("Drag 2–4 guide lines on the photo", None, cx);
                        } else {
                            let me_done = cx.entity();
                            app.develop.update(cx, |d, cx| {
                                d.run_async_command(
                                    "geometry.upright",
                                    json!({"mode": mode_str}),
                                    "Upright",
                                    "geometry.upright",
                                    move |res, cx| {
                                        me_done.update(cx, |app, cx| match res {
                                            Ok(_) => app.show_hud(format!("Upright {name}"), None, cx),
                                            Err(e) => show(app, Some(e)),
                                        });
                                    },
                                    cx,
                                );
                            });
                        }
                        cx.notify();
                    });
                },
            )
            .label("Upright"),
        )
        .when(geo.upright == Upright::Guided || drawing || guide_count > 0, |el| {
            el.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme::GAP))
                    .child(
                        div()
                            .id("guided-draw")
                            .flex_1()
                            .h(px(28.))
                            .rounded(px(theme::RADIUS))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .bg(if drawing { theme::selected() } else { theme::surface() })
                            .text_color(if drawing { theme::accent() } else { theme::label() })
                            .hover(|s| s.bg(theme::surface_hover()))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                me_draw.update(cx, |app, cx| {
                                    app.tools.crop.guided_drawing = !app.tools.crop.guided_drawing;
                                    cx.notify();
                                });
                            })
                            .child(if drawing { format!("Drawing ({guide_count}/4)") } else { format!("Draw guides ({guide_count}/4)") }),
                    )
                    .when(guide_count > 0, |el| {
                        el.child(
                            div()
                                .id("guided-clear")
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(px(theme::RADIUS))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_size(px(12.))
                                .bg(theme::surface())
                                .text_color(theme::label())
                                .hover(|s| s.bg(theme::surface_hover()))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    d_clear.update(cx, |d, cx| {
                                        d.command("geometry.guides", json!({"guides": []}), "Clear guides", "geometry.guides", cx);
                                    });
                                })
                                .child("Clear"),
                        )
                    }),
            )
        })
        .child(geo_slider("geometry.vertical", "Vertical", -100.0, 100.0, 0.0, 1.0, 0))
        .child(geo_slider("geometry.horizontal", "Horizontal", -100.0, 100.0, 0.0, 1.0, 0))
        .child(geo_slider("geometry.rotate", "Rotate", -10.0, 10.0, 0.0, 0.1, 1))
        .child(geo_slider("geometry.aspect", "Aspect", -100.0, 100.0, 0.0, 1.0, 0))
        .child(geo_slider("geometry.scale", "Scale", 50.0, 150.0, 100.0, 1.0, 0))
        .child(geo_slider("geometry.offsetX", "X offset", -100.0, 100.0, 0.0, 1.0, 0))
        .child(geo_slider("geometry.offsetY", "Y offset", -100.0, 100.0, 0.0, 1.0, 0))
        .child(Toggle::new("geo-constrain", "Constrain crop", geo.constrain_crop, move |on, _, cx| {
            d_constrain.update(cx, |d, cx| {
                d.edit_settings(json!({"geometry": {"constrain_crop": on}}), "Constrain crop", "geometry.constrain_crop", cx);
            });
        }))
        .child(
            div()
                .id("geo-reset")
                .h(px(28.))
                .rounded(px(theme::RADIUS))
                .bg(theme::surface())
                .hover(|s| s.bg(theme::surface_hover()).text_color(theme::primary()))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::label())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| d_reset.update(cx, |d, cx| d.reset_section("geometry", cx)))
                .child("Reset transform"),
        )
        .into_any_element()
}

pub fn panel(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let (settings, original, angle, photo_id, cursor) = {
        let d = app.develop.read(cx);
        let Some(settings) = d.settings.clone() else { return Empty.into_any_element() };
        let original = d.fit.as_ref().map_or(1.0, |f| f64::from(f.width) / f64::from(f.height.max(1)));
        (settings, original, d.control_values().get("crop.angle").copied().unwrap_or(0.0), d.photo_id.clone(), d.cursor)
    };
    let entry = window.use_keyed_state("crop-session", cx, move |_, _| Entry { photo_id, cursor });
    let crop = read_crop(&settings);
    let shown = if app.tools.crop.custom { "custom" } else { aspect_value(crop.aspect, original) };
    let me = cx.entity();
    let (pick, slide) = (me.clone(), me.clone());
    let fields = app.tools.crop.custom.then(|| custom::fields(app, window, cx));
    let custom_row = fields.map(|(w, h)| custom::row(&w, &h, cx));
    let error = app.tools.crop.error.clone();
    let items = move || OPTIONS.iter().map(|(value, label)| crate::menu::Entry::Item { label: (*label).to_string(), checked: *value == shown }).collect();
    let toggle_me = me.clone();
    let transform = transform_section(app, &settings, cx);
    div()
        .id("crop-scroll")
        .size_full()
        .overflow_y_scroll()
        .p(px(10.))
        .flex()
        .flex_col()
        .gap(px(theme::GAP))
        .child(header("Crop"))
        .child(Picker::new("crop-aspect", "Aspect", aspect_name(shown), items, move |i, _, cx| {
            if let Some((value, _)) = OPTIONS.get(i) {
                pick.update(cx, |app, cx| {
                    choose_aspect(app, value, cx);
                    cx.notify();
                });
            }
        }))
        .children(custom_row)
        .child(Toggle::new("crop-lock", "Lock aspect", crop.aspect.is_some(), move |locked, _, cx| {
            toggle_me.update(cx, |app, cx| {
                let label = if locked { "Lock crop aspect" } else { "Unlock crop aspect" };
                let error = commands::set_aspect(app, if locked { "current" } else { "free" }, label, cx);
                show(app, error);
                cx.notify();
            })
        }))
        .child(pair(
            button("crop-rotate-aspect", "Rotate aspect (X)", |app, cx| { let e = commands::rotate_aspect(app, cx); show(app, e) }, cx),
            button("crop-auto", "Auto straighten", |app, cx| { let e = commands::auto_straighten(app, cx); show(app, e) }, cx),
        ))
        .child(
            div()
                .capture_any_mouse_down(cx.listener(|app, event: &MouseDownEvent, _, _| app.tools.crop.angle_reset = event.click_count >= 2))
                .child(ParamSlider::new(ElementId::Name("crop-angle".into()), "Angle", angle, -45.0, 45.0).step(0.01).on_change(move |value, _, cx| {
                    slide.update(cx, |app, cx| {
                        change_angle(app, value, cx);
                        cx.notify();
                    })
                })),
        )
        .child(pair(
            button("crop-rotate-left", "Rotate left", |app, cx| orient("rotateLeft", "Rotate left", app, cx), cx),
            button("crop-rotate-right", "Rotate right", |app, cx| orient("rotateRight", "Rotate right", app, cx), cx),
        ))
        .child(pair(
            button("crop-flip-h", "Flip horizontal", |app, cx| orient("flipHorizontal", "Flip horizontal", app, cx), cx),
            button("crop-flip-v", "Flip vertical", |app, cx| orient("flipVertical", "Flip vertical", app, cx), cx),
        ))
        .when_some(error, |d, text| d.child(div().px(px(2.)).text_size(px(12.)).text_color(theme::secondary()).child(text)))
        .child(pair(
            button("crop-reset", "Reset crop", |app, cx| { let e = commands::reset_crop(app, cx); show(app, e) }, cx),
            button("crop-done", "Done", finish, cx),
        ))
        .child(div().my(px(4.)).h(px(1.)).bg(theme::divider()))
        .child(transform)
        .child(keys(entry, cx))
        .into_any_element()
}
