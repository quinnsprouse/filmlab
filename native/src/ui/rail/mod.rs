mod save;
pub(crate) mod store;

use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::app::FilmlabApp;
use super::slider::ParamSlider;
use super::{icon, motion, theme};
use crate::develop::{Compare, CompareSource};
use crate::library::Saving;
use crate::settings::Settings;
use store::Profile;

const CONFIRM_WINDOW: Duration = Duration::from_secs(3);
const MARK_FADE: Duration = Duration::from_millis(150);

struct SnapshotEdit {
    renaming: Option<String>,
    input: Entity<InputState>,
    _sub: Subscription,
}

pub struct State {
    profiles: Vec<Profile>,
    amount: f64,
    confirming: Option<String>,
    saving: Option<save::Form>,
    snapshot_edit: Option<SnapshotEdit>,
}

impl Default for State {
    fn default() -> Self {
        State { profiles: store::load(), amount: 100.0, confirming: None, saving: None, snapshot_edit: None }
    }
}

impl State {
    pub fn curves(&self) -> impl Iterator<Item = &Profile> {
        self.profiles.iter().filter(|p| p.is_curve())
    }

    pub fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    pub fn is_editing_snapshot(&self) -> bool {
        self.snapshot_edit.is_some()
    }

    pub fn profile_name(&self, id: &str) -> Option<&str> {
        self.profiles.iter().find(|p| p.id == id).map(|p| p.name.as_str())
    }
}

pub fn save_curve(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) {
    save::open_curve(app, window, cx);
}

pub fn cancel_save(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    save::cancel(app, cx);
}

pub fn save_form(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) -> AnyElement {
    save::form(app, cx)
}

fn current_snapshot_key(app: &FilmlabApp, cx: &App) -> Option<String> {
    let id = app.develop.read(cx).photo_id.as_deref()?;
    app.library.read(cx).record(id).map(|r| r.file.canonical_key.clone())
}

pub fn start_new_snapshot(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) {
    let Some(key) = current_snapshot_key(app, cx) else { return };
    let default_name = app.snapshots.read(cx).next_default_name(&key);
    open_snapshot_input(app, None, default_name, window, cx);
}

pub fn start_rename_snapshot(app: &mut FilmlabApp, old_name: String, window: &mut Window, cx: &mut Context<FilmlabApp>) {
    open_snapshot_input(app, Some(old_name.clone()), old_name, window, cx);
}

fn open_snapshot_input(app: &mut FilmlabApp, renaming: Option<String>, initial: String, window: &mut Window, cx: &mut Context<FilmlabApp>) {
    let input = cx.new(|cx| InputState::new(window, cx).default_value(initial).placeholder("Snapshot name"));
    let sub = cx.subscribe_in(&input, window, |app, _, event: &InputEvent, _, cx| match event {
        InputEvent::PressEnter { .. } => commit_snapshot_edit(app, cx),
        InputEvent::Blur => cancel_snapshot_edit(app, cx),
        _ => {}
    });
    input.update(cx, |i, cx| i.focus(window, cx));
    app.rail.snapshot_edit = Some(SnapshotEdit { renaming, input, _sub: sub });
    cx.notify();
}

pub fn cancel_snapshot_edit(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    app.rail.snapshot_edit = None;
    cx.notify();
}

fn commit_snapshot_edit(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    let Some(edit) = app.rail.snapshot_edit.take() else { return };
    let name = edit.input.read(cx).value().trim().to_string();
    if name.is_empty() {
        cx.notify();
        return;
    }
    let Some(key) = current_snapshot_key(app, cx) else { return };
    if let Some(old_name) = edit.renaming {
        app.snapshots.update(cx, |s, cx| {
            let _ = s.rename(&key, &old_name, name.clone(), cx);
        });
        app.show_hud(format!("Renamed snapshot to {name}"), None, cx);
    } else {
        let d = app.develop.read(cx);
        let (Some(settings), film) = (d.settings.as_ref().map(Settings::to_value), d.film.clone()) else { return };
        app.snapshots.update(cx, |s, cx| {
            s.save(&key, name.clone(), settings, film, cx);
        });
        app.show_hud(format!("Saved snapshot {name}"), None, cx);
    }
    cx.notify();
}

pub fn rail(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .px(px(12.))
        .py(px(12.))
        .child(snapshots_section(app, window, cx))
        .child(div().h(px(1.)).bg(theme::divider()))
        .child(history_section(app, cx))
        .into_any_element()
}

pub fn profiles_panel(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let develop = app.develop.read(cx);
    let photo = develop.photo_id.clone();
    let applied = develop.applied.as_ref().filter(|a| a.photo_id == photo).map(|a| a.profile_id.clone());
    let thumbnail = photo.and_then(|id| {
        app.library.update(cx, |l, cx| l.want([&id], cx));
        app.library.read(cx).picture(&id).map(|p| p.image.clone())
    });
    let me = cx.entity();
    let profiles = &app.rail.profiles;
    let rows: Vec<AnyElement> = profiles.iter().map(|p| profile_row(app, p, applied.as_deref() == Some(p.id.as_str()), thumbnail.clone(), &me)).collect();
    let amount = app.rail.amount;
    let back_me = me.clone();
    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(theme::GAP))
        .px(px(12.))
        .pt(px(12.))
        .pb(px(12.))
        .child(
            div()
                .h(px(28.))
                .flex_none()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id("profiles-back")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(4.))
                        .py(px(2.))
                        .ml(px(-4.))
                        .rounded(px(theme::RADIUS))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            back_me.update(cx, |app, cx| {
                                app.ui.profiles_open = false;
                                cx.notify();
                            })
                        })
                        .child(div().text_color(theme::label()).child(icon::icon("arrow-left01", px(15.))))
                        .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::focus()).child("Profiles")),
                )
                .child(div().text_size(px(12.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(format!("{} saved", profiles.len()))),
        )
        .when(profiles.is_empty(), |d| {
            d.child(
                div()
                    .px(px(4.))
                    .py(px(6.))
                    .text_size(px(12.))
                    .text_color(theme::tertiary())
                    .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(theme::label()).child("No profiles yet"))
                    .child(div().pt(px(2.)).child("A profile saves a look, such as tone, color and grain, to reuse on other photos.")),
            )
        })
        .when(!profiles.is_empty(), |d| {
            d.child(div().id("profile-rows").min_h_0().flex_1().overflow_y_scroll().flex().flex_col().gap(px(2.)).children(rows))
        })
        .when(!profiles.is_empty(), |d| {
            let me = me.clone();
            d.child(
                div().flex_none().pt(px(4.)).child(
                    ParamSlider::new("profile-amount", "Amount", amount, 0.0, 200.0)
                        .fallback(100.0)
                        .shown(format!("{amount:.0}%"))
                        .on_change(move |value, _, cx| {
                            me.update(cx, |app, cx| {
                                app.rail.amount = value;
                                let active = app.develop.read(cx).applied.as_ref().map(|a| a.profile_id.clone());
                                if let Some(profile) = active.and_then(|id| app.rail.profiles.iter().find(|p| p.id == id).cloned()) {
                                    apply(app, &profile, value, cx);
                                }
                                cx.notify();
                            })
                        }),
                ),
            )
        })
        .child(
            div()
                .id("save-profile")
                .flex_none()
                .h(px(theme::ROW))
                .rounded(px(theme::RADIUS))
                .bg(theme::surface())
                .hover(|s| s.bg(theme::surface_hover()))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::primary())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click({
                    let me = me.clone();
                    move |_, window, cx| me.update(cx, |app, cx| save::open(app, window, cx))
                })
                .child(icon::icon("add01", px(14.)))
                .child("Save as profile"),
        )
        .into_any_element()
}

fn heading(title: &'static str, count: String) -> Div {
    div()
        .h(px(28.))
        .flex_none()
        .px(px(4.))
        .flex()
        .items_center()
        .justify_between()
        .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::label()).child(title))
        .child(div().text_size(px(12.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(count))
}

fn apply(app: &mut FilmlabApp, profile: &Profile, percent: f64, cx: &mut Context<FilmlabApp>) {
    let film = profile.film_look();
    let label = format!("Profile {}", profile.name);
    app.develop.update(cx, |develop, cx| develop.apply_profile(&profile.id, &profile.partial, percent / 100.0, &label, film, cx));
}

fn profile_row(app: &FilmlabApp, profile: &Profile, active: bool, thumbnail: Option<std::sync::Arc<RenderImage>>, me: &Entity<FilmlabApp>) -> AnyElement {
    let confirming = app.rail.confirming.as_deref() == Some(profile.id.as_str());
    let (pick, pid) = (profile.clone(), profile.id.clone());
    let (apply_me, delete_me) = (me.clone(), me.clone());
    let group = SharedString::from(format!("profile-{}", profile.id));
    div()
        .relative()
        .group(group.clone())
        .child(
            div()
                .id(SharedString::from(format!("profile-pick-{}", profile.id)))
                .h(px(52.))
                .w_full()
                .pl(px(6.))
                .pr(px(8.))
                .flex()
                .items_center()
                .gap(px(8.))
                .rounded(px(theme::RADIUS))
                .cursor_pointer()
                .when(active, |d| d.bg(theme::selected()))
                .when(!active, |d| d.hover(|s| s.bg(theme::hover())))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    let pick = pick.clone();
                    apply_me.update(cx, |app, cx| {
                        let amount = app.rail.amount;
                        apply(app, &pick, amount, cx);
                    })
                })
                .child(
                    div().w(px(60.)).h(px(40.)).flex_none().rounded(px(4.)).overflow_hidden().bg(theme::track()).when_some(thumbnail, |d, image| d.child(img(image).size_full().object_fit(ObjectFit::Cover))),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(if active { theme::primary() } else { theme::label() }).child(profile.name.clone()))
                        .child(div().text_size(px(12.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(format!("{} groups", profile.groups.len()))),
                )
                .when(active && !confirming, |d| d.child(div().flex_none().child(icon::icon("tick02", px(14.))))),
        )
        .child(
            div()
                .id(SharedString::from(format!("profile-delete-{}", profile.id)))
                .absolute()
                .top(px(14.))
                .right(px(6.))
                .h(px(24.))
                .min_w(px(24.))
                .px(if confirming { px(8.) } else { px(0.) })
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::label())
                .when(confirming, |d| d.bg(theme::fill_active()).text_color(theme::danger()))
                .when(!confirming, |d| d.opacity(0.).group_hover(group, |s| s.opacity(1.)).hover(|s| s.bg(theme::fill())))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    let pid = pid.clone();
                    delete_me.update(cx, |app, cx| delete(app, pid, cx))
                })
                .child(if confirming { div().child("Delete").into_any_element() } else { icon::icon("delete02", px(14.)).into_any_element() }),
        )
        .into_any_element()
}

fn delete(app: &mut FilmlabApp, id: String, cx: &mut Context<FilmlabApp>) {
    if app.rail.confirming.as_deref() == Some(id.as_str()) {
        app.rail.confirming = None;
        app.rail.profiles.retain(|p| p.id != id);
        store::write_soon(&app.rail.profiles);
    } else {
        app.rail.confirming = Some(id.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CONFIRM_WINDOW).await;
            let _ = this.update(cx, |app, cx| {
                if app.rail.confirming.as_deref() == Some(id.as_str()) {
                    app.rail.confirming = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }
    cx.notify();
}

/// The few history steps worth showing: the newest five, or five around the current step after an undo (with up to
/// two redo steps above it).
fn shown_steps(cursor: usize, count: usize) -> std::ops::Range<usize> {
    const SHOWN: usize = 5;
    let end = (cursor + 3).min(count).max(SHOWN.min(count));
    end.saturating_sub(SHOWN)..end
}

/// Whether the step on screen is on disk, at the end of its row: a dot while the edit waits to be written, like an
/// unsaved document, then a quiet check, or a warning if writing failed. The slot is always there so the row never
/// shifts.
fn save_mark(saving: Saving) -> AnyElement {
    let slot = div().flex_none().size(px(14.)).flex().items_center().justify_center();
    let (key, mark) = match saving {
        Saving::Idle => return slot.into_any_element(),
        Saving::Saving => ("unsaved", div().size(px(6.)).rounded_full().bg(theme::tertiary()).into_any_element()),
        Saving::Saved => ("saved", svg().path("icons/tick02.svg").size(px(12.)).text_color(theme::tertiary()).into_any_element()),
        Saving::Failed => ("failed", svg().path("icons/alert02.svg").size(px(13.)).text_color(theme::danger()).into_any_element()),
    };
    let slot = slot.child(mark);
    if motion::reduced() {
        return slot.into_any_element();
    }
    slot.with_animation(SharedString::from(format!("save-mark-{key}")), Animation::new(MARK_FADE).with_easing(motion::emphasized()), |e, t| e.opacity(t)).into_any_element()
}

fn snapshots_section(app: &FilmlabApp, _window: &mut Window, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let key = current_snapshot_key(app, cx);
    let snaps: Vec<crate::snapshots::Snapshot> = key.as_deref().map(|k| app.snapshots.read(cx).list(k).to_vec()).unwrap_or_default();
    let me = cx.entity();
    let add_me = me.clone();
    let active_before = match &app.develop.read(cx).compare_source {
        CompareSource::Snapshot { name, .. } => Some(name.clone()),
        CompareSource::Original => None,
    };
    let editing = app.rail.snapshot_edit.as_ref().map(|e| (e.renaming.clone(), e.input.clone()));
    let rows: Vec<AnyElement> = snaps
        .into_iter()
        .enumerate()
        .map(|(idx, snap)| {
            if let Some((Some(old), input)) = &editing
                && old == &snap.name
            {
                return div()
                    .flex_none()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(theme::RADIUS))
                    .bg(theme::fill_active())
                    .flex()
                    .items_center()
                    .child(Input::new(input).appearance(false).bordered(false).focus_bordered(false).text_color(theme::primary()))
                    .into_any_element();
            }
            let name = snap.name.clone();
            let name_click = name.clone();
            let name_menu = name.clone();
            let snap_click = snap.clone();
            let snap_menu = snap.clone();
            let is_before = active_before.as_deref() == Some(name.as_str());
            let me_click = me.clone();
            let me_menu = me.clone();
            div()
                .id(SharedString::from(format!("snap-{idx}")))
                .flex_none()
                .h(px(30.))
                .w_full()
                .px(px(10.))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .rounded(px(theme::RADIUS))
                .cursor_pointer()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::label())
                .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    let snap = snap_click.clone();
                    let name = name_click.clone();
                    me_click.update(cx, |app, cx| {
                        if let Ok(settings) = Settings::parse(&snap.settings) {
                            let film = snap.film_settings();
                            app.develop.update(cx, |d, cx| d.restore_snapshot(&name, settings, film, cx));
                            app.show_hud(format!("Restored {name}"), None, cx);
                        }
                    });
                })
                .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                    cx.stop_propagation();
                    let name = name_menu.clone();
                    let snap = snap_menu.clone();
                    let me = me_menu.clone();
                    use crate::menu::{Entry, popup_at};
                    let entries = vec![
                        Entry::Tagged { label: "Restore".into(), checked: false, tag: 1 },
                        Entry::Tagged { label: "Set as Before".into(), checked: is_before, tag: 2 },
                        Entry::Tagged { label: "Update to Current".into(), checked: false, tag: 3 },
                        Entry::Tagged { label: "Rename…".into(), checked: false, tag: 4 },
                        Entry::Separator,
                        Entry::Tagged { label: "Delete".into(), checked: false, tag: 5 },
                    ];
                    let rx = popup_at(window, event.position, entries);
                    let handle = window.window_handle();
                    cx.spawn(async move |cx| {
                        let Ok(Some(tag)) = rx.await else { return };
                        let _ = handle.update(cx, |_, window, cx| {
                            me.update(cx, |app, cx| {
                                let Some(key) = current_snapshot_key(app, cx) else { return };
                                match tag {
                                    1 => {
                                        if let Ok(settings) = Settings::parse(&snap.settings) {
                                            let film = snap.film_settings();
                                            app.develop.update(cx, |d, cx| d.restore_snapshot(&name, settings, film, cx));
                                        }
                                    }
                                    2 => {
                                        if let Ok(settings) = Settings::parse(&snap.settings) {
                                            let film = snap.film_settings();
                                            app.develop.update(cx, |d, cx| {
                                                d.set_compare_source(CompareSource::Snapshot { name: name.clone(), settings: Box::new(settings), film: film.map(Box::new) }, cx);
                                                if d.compare == Compare::After {
                                                    d.set_compare(Compare::Split, cx);
                                                }
                                            });
                                        }
                                    }
                                    3 => {
                                        let d = app.develop.read(cx);
                                        if let Some(settings) = d.settings.as_ref().map(Settings::to_value) {
                                            let film = d.film.clone();
                                            app.snapshots.update(cx, |s, cx| {
                                                s.save(&key, name.clone(), settings, film, cx);
                                            });
                                            app.show_hud(format!("Updated {name}"), None, cx);
                                        }
                                    }
                                    4 => start_rename_snapshot(app, name, window, cx),
                                    5 => {
                                        app.snapshots.update(cx, |s, cx| {
                                            s.delete(&key, &name, cx);
                                        });
                                        app.show_hud(format!("Deleted {name}"), None, cx);
                                    }
                                    _ => {}
                                }
                            });
                        });
                    })
                    .detach();
                })
                .child(div().flex_1().min_w_0().truncate().child(name))
                .when(is_before, |d| d.child(div().flex_none().text_size(px(10.)).text_color(theme::accent()).child("Before")))
                .into_any_element()
        })
        .collect();
    let creating_input = editing.and_then(|(renaming, input)| renaming.is_none().then_some(input));
    div()
        .flex_none()
        .max_h(px(210.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::focus()).child("Snapshots"))
                .child(
                    div()
                        .id("snapshot-add")
                        .size(px(22.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_size(px(14.))
                        .text_color(theme::label())
                        .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, window, cx| {
                            add_me.update(cx, |app, cx| start_new_snapshot(app, window, cx));
                        })
                        .child("+"),
                ),
        )
        .when_some(creating_input, |d, input| {
            d.child(
                div()
                    .flex_none()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(theme::RADIUS))
                    .bg(theme::fill_active())
                    .flex()
                    .items_center()
                    .child(Input::new(&input).appearance(false).bordered(false).focus_bordered(false).text_color(theme::primary())),
            )
        })
        .when(rows.is_empty() && app.rail.snapshot_edit.is_none(), |d| {
            d.child(div().px(px(4.)).py(px(2.)).text_size(px(12.)).text_color(theme::tertiary()).child("Save checkpoints with ⇧⌘N"))
        })
        .when(!rows.is_empty(), |d| {
            d.child(div().id("snapshot-rows").min_h_0().flex_1().overflow_y_scroll().flex().flex_col().gap(px(2.)).children(rows))
        })
        .into_any_element()
}

fn history_section(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let develop = app.develop.read(cx);
    let cursor = develop.cursor;
    let count = develop.history.len();
    let me = cx.entity();
    let library = app.library.read(cx);
    let saving = match develop.photo_id.as_deref() {
        // why: the untouched original of a photo with no sidecar has nothing to save
        Some(id) if cursor == 0 && library.record(id).is_none_or(|r| r.file.sidecar.is_none()) => Saving::Idle,
        Some(_) if develop.unsaved() => Saving::Saving,
        Some(id) => library.saved(id),
        None => Saving::Idle,
    };
    let shown = shown_steps(cursor, count);
    let rows: Vec<AnyElement> = develop.history[shown.clone()]
        .iter()
        .zip(shown)
        .rev()
        .map(|(step, index)| {
            let me_click = me.clone();
            let me_menu = me.clone();
            let step_settings = step.settings.to_value();
            let step_film = step.film.clone();
            let step_label = step.label.clone();
            div()
                .id(SharedString::from(format!("history-{index}")))
                .flex_none()
                .h(px(32.))
                .w_full()
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(theme::RADIUS))
                .cursor_pointer()
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .when(index == cursor, |d| d.bg(theme::selected()).text_color(theme::primary()))
                .when(index < cursor, |d| d.text_color(theme::label()).hover(|s| s.bg(theme::hover())))
                .when(index > cursor, |d| d.text_color(theme::tertiary()).opacity(0.6).hover(|s| s.bg(theme::hover())))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    me_click.update(cx, |app, cx| {
                        app.develop.update(cx, |develop, cx| develop.go_to(index, cx));
                        cx.notify();
                    })
                })
                .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                    cx.stop_propagation();
                    use crate::menu::{Entry, popup_at};
                    let entries = vec![Entry::Tagged { label: "Save Step as Snapshot".into(), checked: false, tag: 1 }];
                    let rx = popup_at(window, event.position, entries);
                    let settings = step_settings.clone();
                    let film = step_film.clone();
                    let label = step_label.clone();
                    let me_menu = me_menu.clone();
                    cx.spawn(async move |cx| {
                        if rx.await.ok().flatten() == Some(1) {
                            me_menu.update(cx, |app, cx| {
                                let Some(key) = current_snapshot_key(app, cx) else { return };
                                let name = if label == "Opened" { app.snapshots.read(cx).next_default_name(&key) } else { label };
                                app.snapshots.update(cx, |s, cx| {
                                    s.save(&key, name.clone(), settings, film, cx);
                                });
                                app.show_hud(format!("Saved snapshot {name}"), None, cx);
                            });
                        }
                    })
                    .detach();
                })
                .gap(px(7.))
                .child(div().flex_1().min_w_0().truncate().child(step.label.clone()))
                .when(index == cursor, |d| d.child(save_mark(saving)))
                .into_any_element()
        })
        .collect();
    div()
        .min_h_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(heading("History", format!("{count} {}", if count == 1 { "step" } else { "steps" })))
        .child(div().id("history-rows").min_h_0().flex_1().overflow_y_scroll().flex().flex_col().gap(px(2.)).children(rows))
        .into_any_element()
}
