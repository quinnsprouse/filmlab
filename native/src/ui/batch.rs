use std::collections::HashSet;

use filmlab_engine::core;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::Value;

use super::app::{FilmlabApp, Mode};
use super::hud::HudAction;
use super::rail::store::{LOOK_GROUPS, PER_PHOTO_GROUPS, group_label};
use super::{icon, theme};
use crate::film::FilmSettings;
use crate::library::{Patch, TrashedPhoto};
use crate::preferences;
use crate::settings::Settings;

const MAX_UNDO: usize = 20;

#[derive(Clone)]
pub struct Clipboard {
    pub source_id: String,
    pub settings: Settings,
    pub film: Option<FilmSettings>,
    pub groups: Vec<String>,
}

#[derive(Clone)]
pub struct UndoEntry {
    pub label: String,
    pub previous: Vec<(String, Settings, Option<Value>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChooserMode {
    Copy,
    Sync,
}

pub struct GroupChooser {
    pub mode: ChooserMode,
    pub chosen: HashSet<&'static str>,
}

#[derive(Default)]
pub struct State {
    pub clipboard: Option<Clipboard>,
    pub chooser: Option<GroupChooser>,
    pub undo: Vec<UndoEntry>,
    pub last_trashed: Option<Vec<TrashedPhoto>>,
}

impl State {
    pub fn is_choosing(&self) -> bool {
        self.chooser.is_some()
    }
}

fn default_groups() -> HashSet<&'static str> {
    let saved = preferences::config().copy_groups;
    let all: Vec<&'static str> = LOOK_GROUPS.iter().chain(PER_PHOTO_GROUPS.iter()).copied().collect();
    let set: HashSet<&'static str> = all.into_iter().filter(|g| saved.iter().any(|s| s == g)).collect();
    if set.is_empty() {
        LOOK_GROUPS.into_iter().chain(["whiteBalance", "light"]).collect()
    } else {
        set
    }
}

fn source_state(app: &FilmlabApp, cx: &App) -> Option<(String, Settings, Option<FilmSettings>)> {
    if app.mode == Mode::Develop {
        let d = app.develop.read(cx);
        return Some((d.photo_id.clone()?, d.settings.clone()?, d.film.clone()));
    }
    let id = app.selected.clone().or_else(|| app.browse.selection.first().cloned())?;
    let rec = app.library.read(cx).record(&id)?;
    let state = rec.state.as_ref()?;
    Some((id, state.settings.clone(), state.film()))
}

pub fn sanitize_masks_for_transfer(partial: &mut Value) {
    let Some(masks) = partial.get_mut("masks").and_then(Value::as_array_mut) else { return };
    for mask in masks.iter_mut() {
        let Some(comps) = mask.get_mut("components").and_then(Value::as_array_mut) else { continue };
        comps.retain_mut(|comp| {
            let Some(shape) = comp.get_mut("shape").and_then(Value::as_object_mut) else { return true };
            match shape.get("kind").and_then(Value::as_str) {
                Some("object") => false,
                Some("prompt") => {
                    shape.remove("seg");
                    shape.remove("detail");
                    true
                }
                _ => true,
            }
        });
    }
    masks.retain(|mask| mask.get("components").and_then(Value::as_array).is_some_and(|c| !c.is_empty()));
}

fn extract_partial(settings: &Settings, film: Option<&FilmSettings>, groups: &[String]) -> Option<(Value, Option<Option<Value>>)> {
    let engine_groups: Vec<&String> = groups.iter().filter(|g| *g != "film").collect();
    let partial_str = core::extract_profile(&settings.json(), &serde_json::to_string(&engine_groups).ok()?).ok()?;
    let mut partial: Value = serde_json::from_str(&partial_str).ok()?;
    sanitize_masks_for_transfer(&mut partial);
    let film_patch = groups
        .iter()
        .any(|g| g == "film")
        .then(|| film.map(|f| f.normalized().to_value()));
    Some((partial, film_patch))
}

pub fn copy_settings(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    let Some((id, settings, film)) = source_state(app, cx) else { return };
    let groups: Vec<String> = default_groups().into_iter().map(String::from).collect();
    app.batch.clipboard = Some(Clipboard { source_id: id, settings, film, groups });
    app.show_hud("Copied settings", Some(HudAction::ChooseCopyGroups), cx);
}

pub fn open_chooser(app: &mut FilmlabApp, mode: ChooserMode, cx: &mut Context<FilmlabApp>) {
    let chosen = app
        .batch
        .clipboard
        .as_ref()
        .filter(|_| mode == ChooserMode::Copy)
        .map(|c| {
            LOOK_GROUPS
                .iter()
                .chain(PER_PHOTO_GROUPS.iter())
                .copied()
                .filter(|g| c.groups.iter().any(|s| s == g))
                .collect()
        })
        .unwrap_or_else(default_groups);
    app.batch.chooser = Some(GroupChooser { mode, chosen });
    cx.notify();
}

pub fn cancel_chooser(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    app.batch.chooser = None;
    cx.notify();
}

fn save_chosen_groups(chosen: &HashSet<&'static str>) -> Vec<String> {
    let groups: Vec<String> = LOOK_GROUPS
        .iter()
        .chain(PER_PHOTO_GROUPS.iter())
        .filter(|g| chosen.contains(*g))
        .map(|g| (*g).to_string())
        .collect();
    let persist = groups.clone();
    preferences::update_config(|c| c.copy_groups = persist);
    groups
}

pub fn paste_settings(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    let Some(clip) = app.batch.clipboard.clone() else {
        app.show_hud("Copy settings first (⌘C)", None, cx);
        return;
    };
    let targets = app.targets();
    if targets.is_empty() {
        return;
    }
    apply_settings_to(app, &clip.settings, clip.film.as_ref(), &clip.groups, &targets, "Paste settings", cx);
}

pub fn paste_previous(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    let Some(current_id) = app.selected.clone() else { return };
    let prev_id = {
        let lib = app.library.read(cx);
        let Some(at) = lib.index_of(&current_id) else { return };
        if at == 0 {
            app.show_hud("No previous photo", None, cx);
            return;
        }
        lib.photos[at - 1].file.id.clone()
    };
    let Some((settings, film)) = app
        .library
        .read(cx)
        .record(&prev_id)
        .and_then(|r| r.state.as_ref())
        .map(|s| (s.settings.clone(), s.film()))
    else {
        return;
    };
    let groups: Vec<String> = default_groups().into_iter().map(String::from).collect();
    apply_settings_to(app, &settings, film.as_ref(), &groups, &[current_id], "Paste from previous", cx);
}

pub fn apply_settings_to(
    app: &mut FilmlabApp,
    settings: &Settings,
    film: Option<&FilmSettings>,
    groups: &[String],
    targets: &[String],
    label: &str,
    cx: &mut Context<FilmlabApp>,
) {
    let Some((partial, film_patch)) = extract_partial(settings, film, groups) else { return };
    let open_id = app.develop.read(cx).photo_id.clone();
    let mut previous = Vec::new();
    let mut off_screen = Vec::new();
    for id in targets {
        if open_id.as_deref() == Some(id.as_str()) {
            let film_arg = film_patch.as_ref().map(|opt| opt.as_ref().and_then(FilmSettings::of));
            app.develop.update(cx, |d, cx| d.apply_paste(&partial, film_arg, label, cx));
        } else {
            if let Some(state) = app.library.read(cx).record(id).and_then(|r| r.state.clone()) {
                previous.push((id.clone(), state.settings, state.film));
            }
            off_screen.push(id.clone());
        }
    }
    if !off_screen.is_empty() {
        app.library.update(cx, |lib, cx| {
            for id in &off_screen {
                lib.apply_patch_to(
                    id,
                    Patch::Merge { partial: partial.clone(), film: film_patch.clone() },
                    cx,
                );
            }
            cx.notify();
        });
        crate::mcp::invalidate_photos(off_screen.clone(), "updated by UI paste", cx);
    }
    let has_undo = !previous.is_empty();
    if has_undo {
        app.batch.undo.push(UndoEntry { label: label.to_string(), previous });
        if app.batch.undo.len() > MAX_UNDO {
            app.batch.undo.remove(0);
        }
    }
    let count = targets.len();
    let msg = if count == 1 {
        label.to_string()
    } else {
        format!("{label} ({count} photos)")
    };
    app.show_hud(msg, has_undo.then_some(HudAction::UndoBatch), cx);
}

pub fn undo_batch(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) -> bool {
    let Some(entry) = app.batch.undo.pop() else { return false };
    let open_id = app.develop.read(cx).photo_id.clone();
    let mut invalidated = Vec::new();
    for (id, settings, film) in entry.previous {
        if open_id.as_deref() == Some(id.as_str()) {
            let film_settings = film.as_ref().and_then(FilmSettings::of);
            app.develop.update(cx, |d, cx| d.restore_snapshot("Undo batch", settings, film_settings, cx));
        } else {
            invalidated.push(id.clone());
            app.library.update(cx, |lib, cx| {
                lib.apply_patch_to(&id, Patch::Replace { settings, film }, cx);
            });
        }
    }
    if !invalidated.is_empty() {
        crate::mcp::invalidate_photos(invalidated, "undid UI batch edit", cx);
    }
    app.show_hud(format!("Undid {}", entry.label), None, cx);
    true
}

pub fn trash_photos(app: &mut FilmlabApp, ids: Vec<String>, cx: &mut Context<FilmlabApp>) {
    if ids.is_empty() {
        return;
    }
    let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let next_candidate = {
        let lib = app.library.read(cx);
        let first_idx = ids.iter().filter_map(|id| lib.index_of(id)).min().unwrap_or(0);
        lib.photos
            .iter()
            .skip(first_idx)
            .chain(lib.photos.iter().take(first_idx).rev())
            .find(|r| !id_set.contains(r.file.id.as_str()))
            .map(|r| r.file.id.clone())
    };
    let open_trashed = app.develop.read(cx).photo_id.as_deref().is_some_and(|id| id_set.contains(id));
    if open_trashed {
        app.develop.update(cx, |d, cx| d.abort_without_flush(cx));
    }
    crate::mcp::invalidate_photos(ids.clone(), "trashed", cx);
    let (plans, fence) = app.library.update(cx, |lib, _| (lib.prepare_trash(&ids), lib.disk_fence()));
    if plans.is_empty() {
        return;
    }
    cx.spawn(async move |this, cx| {
        let outcome = cx
            .background_spawn(async move {
                let mut trashed = Vec::new();
                let mut failed = Vec::new();
                for plan in plans {
                    if let Some(sidecar) = &plan.sidecar {
                        fence.fence_tombstone(sidecar);
                    }
                    match crate::files::trash_item(&plan.path) {
                        Ok(trashed_path) => {
                            let companion = plan.companion.as_ref().and_then(|c| {
                                c.exists().then(|| crate::files::trash_item(c).ok().map(|t| (t, c.clone()))).flatten()
                            });
                            let sidecar = plan.sidecar.as_ref().and_then(|s| {
                                s.exists().then(|| crate::files::trash_item(s).ok().map(|t| (t, s.clone()))).flatten()
                            });
                            trashed.push(TrashedPhoto {
                                id: plan.id,
                                original_path: plan.path,
                                trashed_path,
                                companion,
                                sidecar,
                            });
                        }
                        Err(_) => failed.push(plan),
                    }
                }
                (trashed, failed)
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            let (trashed, failed) = outcome;
            if !failed.is_empty() {
                app.library.read(cx).untombstone_plans(&failed);
            }
            if trashed.is_empty() {
                app.show_hud("Couldn't move to Trash", None, cx);
                return;
            }
            let trashed_ids: Vec<String> = trashed.iter().map(|t| t.id.clone()).collect();
            let count = trashed.len();
            app.library.update(cx, |lib, cx| lib.commit_trash(&trashed_ids, cx));
            app.browse.selection.retain(|id| !trashed_ids.contains(id));
            if let Some(survey) = app.browse.survey.as_mut() {
                survey.ids.retain(|id| !trashed_ids.contains(id));
                if survey.ids.len() < 2 {
                    app.browse.survey = None;
                } else {
                    survey.focused = survey.focused.min(survey.ids.len() - 1);
                }
            }
            if app.selected.as_deref().is_some_and(|s| trashed_ids.iter().any(|t| t == s)) {
                app.selected = next_candidate.clone();
                if let Some(next) = &next_candidate
                    && app.browse.selection.is_empty()
                {
                    app.browse.selection.push(next.clone());
                }
            }
            if open_trashed {
                if let Some(next) = next_candidate {
                    app.open_photo(&next, cx);
                } else {
                    app.set_mode(Mode::Browse, cx);
                }
            }
            app.batch.last_trashed = Some(trashed);
            let msg = if count == 1 {
                "Moved photo to Trash".to_string()
            } else {
                format!("Moved {count} photos to Trash")
            };
            app.show_hud(msg, Some(HudAction::UndoTrash), cx);
        });
    })
    .detach();
}

pub fn undo_trash(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    let Some(items) = app.batch.last_trashed.take() else { return };
    cx.spawn(async move |this, cx| {
        let restored = cx
            .background_spawn(async move {
                let mut ok = Vec::new();
                for item in items {
                    if crate::files::put_back_item(&item.trashed_path, &item.original_path).is_ok() {
                        if let Some((t, orig)) = &item.companion {
                            let _ = crate::files::put_back_item(t, orig);
                        }
                        if let Some((t, orig)) = &item.sidecar {
                            let _ = crate::files::put_back_item(t, orig);
                        }
                        ok.push(item);
                    }
                }
                ok
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            let count = restored.len();
            if count > 0 {
                app.library.update(cx, |lib, cx| lib.restore_trashed(&restored, cx));
                let msg = if count == 1 { "Put photo back".to_string() } else { format!("Put {count} photos back") };
                app.show_hud(msg, None, cx);
            }
        });
    })
    .detach();
}

fn checkbox_row(group: &'static str, on: bool, me: &Entity<FilmlabApp>) -> AnyElement {
    let me = me.clone();
    div()
        .id(SharedString::from(format!("batch-group-{group}")))
        .min_h(px(30.))
        .w_full()
        .px(px(10.))
        .py(px(4.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .rounded(px(theme::RADIUS))
        .bg(theme::surface())
        .hover(|s| s.bg(theme::surface_hover()))
        .cursor_pointer()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if on { theme::primary() } else { theme::label() })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            me.update(cx, |app, cx| {
                if let Some(chooser) = &mut app.batch.chooser {
                    if !chooser.chosen.remove(group) {
                        chooser.chosen.insert(group);
                    }
                    cx.notify();
                }
            });
        })
        .child(group_label(group))
        .child(
            div()
                .flex_none()
                .size(px(16.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .when(on, |d| d.bg(theme::accent()).text_color(theme::backdrop()))
                .when(!on, |d| d.bg(theme::track()))
                .when(on, |d| d.child(icon::icon("tick02", px(11.)))),
        )
        .into_any_element()
}

pub fn chooser_panel(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let Some(chooser) = &app.batch.chooser else { return Empty.into_any_element() };
    let me = cx.entity();
    let mode = chooser.mode;
    let title = match mode {
        ChooserMode::Copy => "Copy settings",
        ChooserMode::Sync => "Sync settings",
    };
    let action_label = match mode {
        ChooserMode::Copy => "Copy",
        ChooserMode::Sync => "Sync",
    };
    let chosen_count = chooser.chosen.len();
    let cancel_me = me.clone();
    let submit_me = me.clone();
    let all_me = me.clone();
    let none_me = me.clone();
    div()
        .size_full()
        .flex()
        .flex_col()
        .px(px(12.))
        .py(px(12.))
        .gap(px(8.))
        .child(
            div()
                .h(px(28.))
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::focus()).child(title))
                .child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("chooser-all")
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(theme::label())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover()))
                                .on_click(move |_, _, cx| {
                                    all_me.update(cx, |app, cx| {
                                        if let Some(c) = &mut app.batch.chooser {
                                            c.chosen = LOOK_GROUPS.iter().chain(PER_PHOTO_GROUPS.iter()).copied().collect();
                                            cx.notify();
                                        }
                                    });
                                })
                                .child("All"),
                        )
                        .child(
                            div()
                                .id("chooser-none")
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(theme::label())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover()))
                                .on_click(move |_, _, cx| {
                                    none_me.update(cx, |app, cx| {
                                        if let Some(c) = &mut app.batch.chooser {
                                            c.chosen.clear();
                                            cx.notify();
                                        }
                                    });
                                })
                                .child("None"),
                        ),
                ),
        )
        .child(
            div()
                .id("batch-groups-scroll")
                .min_h_0()
                .flex_1()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::tertiary()).child("LOOK"))
                .children(LOOK_GROUPS.iter().map(|g| checkbox_row(g, chooser.chosen.contains(g), &me)))
                .child(div().pt(px(8.)).text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::tertiary()).child("PER PHOTO"))
                .children(PER_PHOTO_GROUPS.iter().map(|g| checkbox_row(g, chooser.chosen.contains(g), &me))),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .gap(px(theme::GAP))
                .child(
                    div()
                        .id("batch-cancel")
                        .flex_1()
                        .h(px(32.))
                        .rounded(px(theme::RADIUS))
                        .bg(theme::surface())
                        .hover(|s| s.bg(theme::surface_hover()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::label())
                        .on_click(move |_, _, cx| cancel_me.update(cx, cancel_chooser))
                        .child("Cancel"),
                )
                .child(
                    div()
                        .id("batch-apply")
                        .flex_1()
                        .h(px(32.))
                        .rounded(px(theme::RADIUS))
                        .bg(if chosen_count > 0 { theme::accent() } else { theme::surface() })
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(chosen_count > 0, |d| d.cursor_pointer())
                        .when(chosen_count == 0, |d| d.opacity(0.4))
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if chosen_count > 0 { theme::backdrop() } else { theme::tertiary() })
                        .when(chosen_count > 0, |d| {
                            d.on_click(move |_, _, cx| {
                                submit_me.update(cx, |app, cx| {
                                    let Some(chooser) = app.batch.chooser.take() else { return };
                                    let groups = save_chosen_groups(&chooser.chosen);
                                    let Some((src_id, settings, film)) = source_state(app, cx) else { return };
                                    match chooser.mode {
                                        ChooserMode::Copy => {
                                            app.batch.clipboard = Some(Clipboard { source_id: src_id, settings, film, groups });
                                            app.show_hud("Copied selected settings", None, cx);
                                        }
                                        ChooserMode::Sync => {
                                            let targets: Vec<String> = app.targets().into_iter().filter(|id| id != &src_id).collect();
                                            if !targets.is_empty() {
                                                apply_settings_to(app, &settings, film.as_ref(), &groups, &targets, "Synced settings", cx);
                                            }
                                        }
                                    }
                                    cx.notify();
                                });
                            })
                        })
                        .child(action_label),
                ),
        )
        .into_any_element()
}
