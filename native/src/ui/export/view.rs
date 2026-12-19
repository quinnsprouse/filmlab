use std::sync::atomic::Ordering;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::run::{COLOR_SPACES, CONFLICTS, Destination, FORMATS, Format, METADATA_MODES, NAMINGS, SHARPEN_AMOUNTS, SHARPENS, Sharpen};
use super::{Phase, back, choose_destination, close, ids, start};
use crate::menu::Entry;
use crate::preferences;
use crate::ui::app::FilmlabApp;
use crate::ui::controls::{Picker, Segmented, Toggle, header};
use crate::ui::slider::ParamSlider;
use crate::ui::{icon, theme};

fn plural(count: usize) -> String {
    if count == 1 { "1 photo".into() } else { format!("{count} photos") }
}

fn button(
    id: &'static str,
    label: impl Into<SharedString>,
    primary: bool,
    enabled: bool,
    cx: &mut Context<FilmlabApp>,
    on_click: impl Fn(&mut FilmlabApp, &mut Window, &mut Context<FilmlabApp>) + 'static,
) -> impl IntoElement {
    let base = div()
        .id(id)
        .h(px(32.))
        .px(px(14.))
        .flex()
        .items_center()
        .rounded(px(theme::RADIUS))
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    let styled = if primary { base.bg(theme::fill_active()).text_color(theme::primary()) } else { base.text_color(theme::label()) };
    if enabled {
        styled
            .cursor_pointer()
            .hover(|s| s.bg(theme::selected()).text_color(theme::focus()))
            .on_click(cx.listener(move |app, _, window, cx| on_click(app, window, cx)))
            .child(label.into())
    } else {
        styled.opacity(0.4).child(label.into())
    }
}

fn destination_label(dest: &Destination) -> String {
    match dest {
        Destination::ExportsSubfolder => "Exports subfolder".into(),
        Destination::SameFolder => "Next to originals".into(),
        Destination::Custom(p) => p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string()),
    }
}

fn form(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> Vec<AnyElement> {
    let choices = app.export.choices.clone();
    let more_open = app.export.more_open;
    let me = cx.entity();
    let (formats, bits, sizes, dest_me, more_me) = (me.clone(), me.clone(), me.clone(), me.clone(), me.clone());
    let mut rows = vec![
        Segmented::new("export-format", FORMATS.iter().map(|f| (SharedString::from(f.label()), *f == choices.format)).collect(), move |i, _, cx| {
            formats.update(cx, |app, cx| {
                app.export.choices.format = FORMATS[i];
                if FORMATS[i] == Format::Tiff {
                    app.export.choices.bit_depth = 16;
                }
                cx.notify();
            })
        })
        .label("Format")
        .into_any_element(),
    ];
    if matches!(choices.format, Format::Png | Format::Tiff) {
        let is_16 = choices.bit_depth == 16;
        rows.push(
            Segmented::new("export-bits", vec![("8-bit".into(), !is_16), ("16-bit".into(), is_16)], move |i, _, cx| {
                bits.update(cx, |app, cx| {
                    app.export.choices.bit_depth = if i == 1 { 16 } else { 8 };
                    cx.notify();
                });
            })
            .label("Bit depth")
            .into_any_element(),
        );
    }
    if choices.format == Format::Jpeg {
        let me_q = me.clone();
        rows.push(
            ParamSlider::new("export-quality", "Quality", f64::from(choices.quality), 1.0, 100.0)
                .fallback(90.0)
                .on_change(move |v, _, cx| {
                    me_q.update(cx, |app, cx| {
                        app.export.choices.quality = v.round().clamp(1.0, 100.0) as u32;
                        cx.notify();
                    })
                })
                .into_any_element(),
        );
    }
    rows.push(
        Segmented::new("export-size", vec![("Full size".into(), choices.long_edge.is_none()), ("Long edge".into(), choices.long_edge.is_some())], move |i, _, cx| {
            sizes.update(cx, |app, cx| {
                app.export.choices.long_edge = (i == 1).then_some(2048);
                cx.notify();
            })
        })
        .label("Size")
        .into_any_element(),
    );
    if let Some(edge) = choices.long_edge {
        let me_e = me.clone();
        rows.push(
            ParamSlider::new("export-edge", "Long edge", f64::from(edge), 64.0, 8192.0)
                .step(64.0)
                .fallback(2048.0)
                .shown(format!("{edge} px"))
                .on_change(move |v, _, cx| {
                    me_e.update(cx, |app, cx| {
                        app.export.choices.long_edge = Some(v.round().max(64.0) as u32);
                        cx.notify();
                    })
                })
                .into_any_element(),
        );
    }
    let recents: Vec<std::path::PathBuf> = preferences::config().recent_export_destinations.into_iter().filter(|p| p.is_dir()).collect();
    let cur_dest = choices.destination.clone();
    let recents_menu = recents.clone();
    let recents_pick = recents;
    let cur_dest_menu = cur_dest.clone();
    rows.push(
        Picker::new(
            "export-dest",
            "Destination",
            destination_label(&cur_dest),
            move || {
                let mut entries = vec![
                    Entry::Item { label: "Exports subfolder".into(), checked: cur_dest_menu == Destination::ExportsSubfolder },
                    Entry::Item { label: "Next to originals".into(), checked: cur_dest_menu == Destination::SameFolder },
                ];
                for p in &recents_menu {
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string());
                    entries.push(Entry::Item { label: name, checked: cur_dest_menu == Destination::Custom(p.clone()) });
                }
                entries.push(Entry::Separator);
                entries.push(Entry::Item { label: "Choose folder…".into(), checked: false });
                entries
            },
            move |i, _, cx| {
                let recents_pick = recents_pick.clone();
                dest_me.update(cx, |app, cx| {
                    if i == 0 {
                        app.export.choices.destination = Destination::ExportsSubfolder;
                    } else if i == 1 {
                        app.export.choices.destination = Destination::SameFolder;
                    } else if let Some(dir) = recents_pick.get(i - 2) {
                        app.export.choices.destination = Destination::Custom(dir.clone());
                    } else {
                        choose_destination(cx);
                        return;
                    }
                    cx.notify();
                });
            },
        )
        .into_any_element(),
    );

    rows.push(
        div()
            .id("export-more")
            .h(px(28.))
            .mt(px(4.))
            .flex()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::label())
            .hover(|s| s.text_color(theme::primary()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                more_me.update(cx, |app, cx| {
                    app.export.more_open = !app.export.more_open;
                    cx.notify();
                });
            })
            .child("Color, Sharpening, Metadata & Naming")
            .child(icon::icon(if more_open { "arrow-down01" } else { "arrow-right01" }, px(13.)))
            .into_any_element(),
    );

    if more_open {
        let (me_cs, me_sh, me_sa, me_md, me_loc, me_nm, me_cf) = (me.clone(), me.clone(), me.clone(), me.clone(), me.clone(), me.clone(), me.clone());
        rows.push(
            Segmented::new("export-cs", COLOR_SPACES.iter().map(|c| (SharedString::from(c.label()), *c == choices.color_space)).collect(), move |i, _, cx| {
                me_cs.update(cx, |app, cx| {
                    app.export.choices.color_space = COLOR_SPACES[i];
                    cx.notify();
                });
            })
            .label("Color space")
            .into_any_element(),
        );
        rows.push(
            Segmented::new("export-sharpen", SHARPENS.iter().map(|s| (SharedString::from(s.label()), *s == choices.sharpen)).collect(), move |i, _, cx| {
                me_sh.update(cx, |app, cx| {
                    app.export.choices.sharpen = SHARPENS[i];
                    cx.notify();
                });
            })
            .label("Sharpen")
            .into_any_element(),
        );
        if choices.sharpen != Sharpen::None {
            rows.push(
                Segmented::new("export-sharpen-amt", SHARPEN_AMOUNTS.iter().map(|a| (SharedString::from(a.label()), *a == choices.sharpen_amount)).collect(), move |i, _, cx| {
                    me_sa.update(cx, |app, cx| {
                        app.export.choices.sharpen_amount = SHARPEN_AMOUNTS[i];
                        cx.notify();
                    });
                })
                .label("Amount")
                .into_any_element(),
            );
        }
        rows.push(
            Segmented::new("export-meta", METADATA_MODES.iter().map(|m| (SharedString::from(m.label()), *m == choices.metadata)).collect(), move |i, _, cx| {
                me_md.update(cx, |app, cx| {
                    app.export.choices.metadata = METADATA_MODES[i];
                    cx.notify();
                });
            })
            .label("Metadata")
            .into_any_element(),
        );
        rows.push(
            Toggle::new("export-no-gps", "Remove location", choices.remove_location, move |on, _, cx| {
                me_loc.update(cx, |app, cx| {
                    app.export.choices.remove_location = on;
                    cx.notify();
                });
            })
            .into_any_element(),
        );
        rows.push(
            Segmented::new("export-naming", NAMINGS.iter().map(|n| (SharedString::from(n.label()), *n == choices.naming)).collect(), move |i, _, cx| {
                me_nm.update(cx, |app, cx| {
                    app.export.choices.naming = NAMINGS[i];
                    cx.notify();
                });
            })
            .label("Naming")
            .into_any_element(),
        );
        rows.push(
            Segmented::new("export-conflict", CONFLICTS.iter().map(|c| (SharedString::from(c.label()), *c == choices.conflict)).collect(), move |i, _, cx| {
                me_cf.update(cx, |app, cx| {
                    app.export.choices.conflict = CONFLICTS[i];
                    cx.notify();
                });
            })
            .label("If exists")
            .into_any_element(),
        );
    }
    rows
}

fn note(text: impl Into<SharedString>) -> Div {
    div().text_size(px(12.)).text_color(theme::tertiary()).child(text.into())
}

fn progress(app: &FilmlabApp) -> Div {
    let state = &app.export;
    let shown = (state.finished + 1).min(state.total);
    let text = if state.stopped() { "Stopping…".to_string() } else { format!("Exporting {shown} of {}…", state.total) };
    let fraction = if state.total == 0 { 0.0 } else { state.finished as f32 / state.total as f32 };
    div()
        .flex()
        .flex_col()
        .gap(px(theme::GAP))
        .child(div().text_size(px(13.)).text_color(theme::label()).child(text))
        .child(div().h(px(6.)).w_full().rounded(px(3.)).bg(theme::track()).child(div().h_full().w(relative(fraction)).rounded(px(3.)).bg(theme::handle())))
}

fn summary(app: &FilmlabApp) -> Div {
    let state = &app.export;
    let verb = if state.stopped() { "Stopped after " } else { "Exported " };
    let where_str = destination_label(&state.choices.destination);
    let headline = if state.exported.is_empty() && !state.errors.is_empty() {
        "Nothing was exported".to_string()
    } else {
        format!("{verb}{} ({where_str})", plural(state.exported.len()))
    };
    div()
        .flex()
        .flex_col()
        .gap(px(theme::GAP))
        .child(div().text_size(px(13.)).text_color(theme::label()).child(headline))
        .children(state.errors.iter().map(|e| div().text_size(px(12.)).text_color(theme::danger()).child(e.clone())))
}

fn footer(app: &FilmlabApp, count: usize, cx: &mut Context<FilmlabApp>) -> Div {
    let row = div().mt(px(16.)).flex().justify_end().gap(px(theme::GAP));
    match app.export.phase {
        Phase::Idle => row
            .child(button("export-cancel", "Cancel", false, true, cx, close))
            .child(button("export-go", format!("Export {}", plural(count)), true, count > 0, cx, |app, _, cx| start(app, cx))),
        Phase::Running => row.child(button("export-stop", "Cancel", false, !app.export.stopped(), cx, |app, _, cx| {
            app.export.cancel.store(true, Ordering::Relaxed);
            cx.notify();
        })),
        Phase::Done => {
            let first = app.export.exported.first().and_then(|p| p.parent()).map(|p| p.to_path_buf());
            let failed = !app.export.errors.is_empty();
            row.when(failed, |r| r.child(button("export-back", "Back", false, true, cx, |app, _, cx| back(app, cx))))
                .when_some(first, |r, folder| r.child(button("export-reveal", "Show in Finder", false, true, cx, move |_, _, cx| cx.reveal_path(&folder))))
                .child(button("export-done", "Done", true, true, cx, close))
        }
    }
}

pub fn dialog(app: &mut FilmlabApp, _window: &mut Window, cx: &mut Context<FilmlabApp>) -> Option<AnyElement> {
    if !app.export.open {
        return None;
    }
    let focus = app.export.focus.clone()?;
    let count = ids(app, cx).len();
    let shown = if app.export.phase == Phase::Idle { count } else { app.export.total };
    let destination_note = match &app.export.choices.destination {
        Destination::ExportsSubfolder => app
            .library
            .read(cx)
            .folder
            .as_ref()
            .and_then(|f| f.file_name())
            .map(|n| format!("Saved to {}/Exports", n.to_string_lossy()))
            .unwrap_or_else(|| "Open a folder first".into()),
        Destination::SameFolder => "Saved next to each original photo".into(),
        Destination::Custom(p) => format!("Saved to {}", p.display()),
    };
    let body = match app.export.phase {
        Phase::Idle => div().flex().flex_col().gap(px(theme::GAP)).children(form(app, cx)).child(div().pt(px(4.)).child(note(destination_note))),
        Phase::Running => progress(app),
        Phase::Done => summary(app),
    };
    let panel = div()
        .id("export-panel")
        .w(px(460.))
        .max_h(px(640.))
        .overflow_y_scroll()
        .p(px(18.))
        .rounded(px(22.))
        .bg(theme::sheet_bg())
        .border_1()
        .border_color(theme::outline())
        .shadow_lg()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(header(format!("Export {}", plural(shown))))
        .child(body)
        .child(footer(app, count, cx));
    Some(
        div()
            .id("export-dialog")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0.0, 0.0, 0.0, 0.45))
            .occlude()
            .track_focus(&focus)
            .key_context("Dialog")
            .on_mouse_down(MouseButton::Left, cx.listener(|app, _, window, cx| if app.export.phase != Phase::Running { close(app, window, cx) }))
            .on_key_down(cx.listener(|app, event: &KeyDownEvent, window, cx| {
                cx.stop_propagation();
                match event.keystroke.key.as_str() {
                    "escape" => close(app, window, cx),
                    "enter" if app.export.phase == Phase::Idle => start(app, cx),
                    "enter" if app.export.phase == Phase::Done => close(app, window, cx),
                    _ => {}
                }
            }))
            .child(panel)
            .into_any_element(),
    )
}
