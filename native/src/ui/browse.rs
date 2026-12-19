use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::app::{FilmlabApp, Mode, OpenFolder};
use super::batch::{self, ChooserMode};
use super::controls::{Segmented, Toggle};
use super::grid::{self, CAPTION, CAPTION_GAP, GAP_X, GAP_Y, GRID_STEPS, Grid, HEADER_GAP, PAD_TOP, PAD_X, SECTION_END, Section, day_label, passes, stock_name, tile_height};
use super::{export, icon, theme};
use crate::library::PhotoRecord;
use crate::menu::{Entry, popup_at};
use crate::preferences;
use crate::settings::Settings;

const PREVIEW_COUNT: usize = 3;
const QUIET_BEFORE_ANALYSIS: Duration = Duration::from_millis(1500);
const LABEL_NAMES: [(&str, &str); 5] = [
    ("red", "Red"),
    ("yellow", "Yellow"),
    ("green", "Green"),
    ("blue", "Blue"),
    ("purple", "Purple"),
];

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Picks,
    Rejected,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    #[default]
    Newest,
    Oldest,
    Name,
    Rating,
    Edited,
}

#[derive(Clone, PartialEq, Eq, Default)]
pub struct BrowseFilter {
    pub flag: Filter,
    pub min_rating: u8,
    pub label: Option<String>,
    pub edited: Option<bool>,
    pub stock: Option<String>,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub query: String,
}

impl BrowseFilter {
    pub fn has_secondary(&self) -> bool {
        self.min_rating > 0
            || self.label.is_some()
            || self.edited.is_some()
            || self.stock.is_some()
            || self.camera.is_some()
            || self.lens.is_some()
            || !self.query.trim().is_empty()
    }
}

pub struct SurveyState {
    pub ids: Vec<String>,
    pub focused: usize,
    pub zoomed: bool,
}

pub struct State {
    pub filter: Filter,
    pub min_rating: u8,
    pub label_filter: Option<String>,
    pub edited_filter: Option<bool>,
    pub stock_filter: Option<String>,
    pub camera_filter: Option<String>,
    pub lens_filter: Option<String>,
    pub query: String,
    pub search_open: bool,
    search_input: Option<(Entity<InputState>, Subscription)>,
    pub sort: Sort,
    pub grid_step: usize,
    pub selection: Vec<String>,
    pub survey: Option<SurveyState>,
    anchor: Option<String>,
    scroll: ScrollHandle,
    tiles: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    order: Vec<String>,
    grid: Grid,
    first_drawn: Option<usize>,
    counts: std::cell::Cell<(u64, usize, usize)>,
    idle: IdleAnalysis,
}

/// Estimates depth on the Neural Engine for the shoot's keepers while Browse sits still, one photo at a time, so
/// opening one in Masks finds its depth ready. Scripted runs never start it, to stay deterministic.
struct IdleAnalysis {
    allowed: bool,
    last_input: Instant,
    analysed: HashSet<PathBuf>,
    run: Option<Task<()>>,
    finished: bool,
}

impl Default for IdleAnalysis {
    fn default() -> Self {
        let scripted = ["FILMLAB_E2E", "FILMLAB_BACKGROUND"].iter().any(|k| std::env::var_os(k).is_some());
        IdleAnalysis { allowed: !scripted, last_input: Instant::now(), analysed: HashSet::new(), run: None, finished: true }
    }
}

impl IdleAnalysis {
    fn quiet_left(&self) -> Option<Duration> {
        QUIET_BEFORE_ANALYSIS.checked_sub(self.last_input.elapsed()).filter(|left| !left.is_zero())
    }
}

struct IdleJob {
    path: PathBuf,
    facts: String,
    defaults: Settings,
}

impl Default for State {
    fn default() -> Self {
        let step = preferences::session().grid_step.unwrap_or(1).min(GRID_STEPS.len() - 1);
        State {
            filter: Filter::All,
            min_rating: 0,
            label_filter: None,
            edited_filter: None,
            stock_filter: None,
            camera_filter: None,
            lens_filter: None,
            query: String::new(),
            search_open: false,
            search_input: None,
            sort: Sort::Newest,
            grid_step: step,
            selection: Vec::new(),
            survey: None,
            anchor: None,
            scroll: ScrollHandle::new(),
            tiles: Rc::default(),
            order: Vec::new(),
            grid: Grid::default(),
            first_drawn: None,
            counts: std::cell::Cell::new((0, 0, 0)),
            idle: IdleAnalysis::default(),
        }
    }
}

impl State {
    pub fn tile(&self, id: &str) -> Option<Bounds<Pixels>> {
        self.tiles.borrow().get(id).copied()
    }

    pub fn order(&self) -> &[String] {
        &self.order
    }

    pub fn scrolled(&self) -> f32 {
        -f32::from(self.scroll.offset().y)
    }

    pub fn row_height(&self) -> f32 {
        GRID_STEPS[self.grid_step.min(GRID_STEPS.len() - 1)]
    }

    pub fn active_filter(&self) -> BrowseFilter {
        BrowseFilter {
            flag: self.filter,
            min_rating: self.min_rating,
            label: self.label_filter.clone(),
            edited: self.edited_filter,
            stock: self.stock_filter.clone(),
            camera: self.camera_filter.clone(),
            lens: self.lens_filter.clone(),
            query: self.query.clone(),
        }
    }

    pub fn clear_secondary_filters(&mut self) {
        self.min_rating = 0;
        self.label_filter = None;
        self.edited_filter = None;
        self.stock_filter = None;
        self.camera_filter = None;
        self.lens_filter = None;
        self.query.clear();
        self.search_open = false;
        self.search_input = None;
    }

    fn regroup(&mut self, library: &crate::library::Library) {
        let filter = self.active_filter();
        let rh = self.row_height();
        if self.grid.regroup(library, &filter, self.sort, rh) {
            self.order = self.grid.order();
        }
    }

    fn measure_header(&mut self) -> bool {
        let Some(rows) = self.first_drawn.take() else { return false };
        let Some(first) = self.scroll.bounds_for_item(0) else { return false };
        self.grid.measured(f32::from(first.size.height), rows)
    }
}

struct Face {
    id: String,
    index: usize,
    width: f32,
    row_height: f32,
    flag: String,
    rating: u8,
    label: Option<String>,
    edited: bool,
    failed: bool,
    image: Option<Arc<RenderImage>>,
}

fn face_of(tile: &grid::Tile, row_height: f32, record: &PhotoRecord, image: Option<Arc<RenderImage>>) -> Face {
    Face {
        id: tile.id.clone(),
        index: tile.index,
        width: tile.width,
        row_height,
        flag: record.state.as_ref().map(|s| s.flag.clone()).unwrap_or_default(),
        rating: record.state.as_ref().map_or(0, |s| s.rating),
        label: record.state.as_ref().and_then(|s| s.label.clone()),
        edited: record.is_edited(),
        failed: record.error.is_some(),
        image,
    }
}

fn count_label(n: usize) -> String {
    format!("{n} {}", if n == 1 { "photo" } else { "photos" })
}

struct Shown {
    rows: std::ops::Range<usize>,
    faces: Vec<Vec<Face>>,
}

struct DayRow {
    key: String,
    label: String,
    count: usize,
}

struct Drawn {
    at: usize,
    rows: usize,
    height: f32,
    rows_height: f32,
    row_height: f32,
    shown: Option<(usize, Shown)>,
}

impl FilmlabApp {
    /// A key, click or scroll in Browse: idle analysis waits until the shoot has been still for a moment again.
    pub fn browse_input(&mut self, cx: &mut Context<Self>) {
        self.browse.idle.last_input = Instant::now();
        self.arm_idle_analysis(cx);
    }

    /// Starts idle analysis in Browse once the shoot sits still, and stops it in Develop.
    pub fn arm_idle_analysis(&mut self, cx: &mut Context<Self>) {
        let idle = &mut self.browse.idle;
        if self.mode != Mode::Browse || !idle.allowed {
            idle.run = None;
            idle.finished = true;
            return;
        }
        if !idle.finished || !crate::depth::fast_available() {
            return;
        }
        idle.finished = false;
        idle.run = Some(cx.spawn(async move |this, cx| analyse_while_idle(this, cx).await));
    }

    fn next_idle_job(&self, cx: &App) -> Option<IdleJob> {
        let analysed = &self.browse.idle.analysed;
        let library = self.library.read(cx);
        let record = library.idle_analysis_candidates(1, |r| analysed.contains(&r.file.path)).into_iter().next()?;
        let probed = record.probed.as_ref()?;
        Some(IdleJob { path: record.file.path.clone(), facts: probed.facts_str().into_owned(), defaults: probed.defaults.clone() })
    }

    /// Listens ahead of every element for the input that holds idle analysis back.
    pub fn browse_input_watch(&self, cx: &mut Context<Self>) -> AnyElement {
        let me = cx.entity();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let on_down = me.clone();
                window.on_mouse_event(move |_: &MouseDownEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        on_down.update(cx, |app, cx| app.browse_input(cx));
                    }
                });
                let on_scroll = me.clone();
                window.on_mouse_event(move |_: &ScrollWheelEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        on_scroll.update(cx, |app, cx| app.browse_input(cx));
                    }
                });
                let on_key = me.clone();
                window.on_key_event(move |_: &KeyDownEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        on_key.update(cx, |app, cx| app.browse_input(cx));
                    }
                });
            },
        )
        .absolute()
        .size_0()
        .into_any_element()
    }

    pub fn step_grid_size(&mut self, delta: isize, cx: &mut Context<Self>) {
        let max = (GRID_STEPS.len() - 1) as isize;
        let next = (self.browse.grid_step as isize + delta).clamp(0, max) as usize;
        if next != self.browse.grid_step {
            self.browse.grid_step = next;
            preferences::update_session(|s| s.grid_step = Some(next));
            cx.notify();
        }
    }

    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::Browse {
            self.set_mode(Mode::Browse, cx);
        }
        self.browse.search_open = true;
        if self.browse.search_input.is_none() {
            let initial = self.browse.query.clone();
            let input = cx.new(|cx| InputState::new(window, cx).default_value(initial).placeholder("Filter by name, camera, lens, film…"));
            let sub = cx.subscribe_in(&input, window, |app, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    app.browse.query = input.read(cx).value().to_string();
                    cx.notify();
                }
            });
            self.browse.search_input = Some((input, sub));
        }
        if let Some((input, _)) = &self.browse.search_input {
            input.update(cx, |i, cx| i.focus(window, cx));
        }
        cx.notify();
    }

    pub fn close_search(&mut self, cx: &mut Context<Self>) {
        self.browse.search_open = false;
        self.browse.query.clear();
        self.browse.search_input = None;
        cx.notify();
    }

    pub fn toggle_survey(&mut self, cx: &mut Context<Self>) {
        if self.mode != Mode::Browse {
            self.set_mode(Mode::Browse, cx);
        }
        if self.browse.survey.is_some() {
            self.browse.survey = None;
            cx.notify();
            return;
        }
        let mut ids: Vec<String> = self.browse.selection.iter().take(12).cloned().collect();
        if ids.len() < 2 {
            let order = self.browse.order.clone();
            if let Some(cur) = self.selected.as_deref()
                && let Some(pos) = order.iter().position(|x| x == cur)
            {
                ids = order[pos..order.len().min(pos + 2)].to_vec();
            } else {
                ids = order.into_iter().take(2).collect();
            }
        }
        if ids.len() < 2 {
            self.show_hud("Select 2–12 photos for Survey view", None, cx);
            return;
        }
        self.selected = ids.first().cloned();
        self.browse.survey = Some(SurveyState { ids, focused: 0, zoomed: false });
        cx.notify();
    }

    pub fn drop_from_survey(&mut self, cx: &mut Context<Self>) {
        let Some(survey) = self.browse.survey.as_mut() else { return };
        if survey.ids.len() <= 2 {
            self.browse.survey = None;
            cx.notify();
            return;
        }
        survey.ids.remove(survey.focused);
        survey.focused = survey.focused.min(survey.ids.len() - 1);
        self.selected = survey.ids.get(survey.focused).cloned();
        cx.notify();
    }

    pub fn click_tile(&mut self, id: &str, range: bool, toggle: bool, cx: &mut Context<Self>) {
        let b = &mut self.browse;
        if range {
            let anchor = b.anchor.clone().or_else(|| self.selected.clone());
            let ids = &b.order;
            let (from, to) = (anchor.and_then(|a| ids.iter().position(|x| *x == a)), ids.iter().position(|x| x == id));
            b.selection = match (from, to) {
                (Some(f), Some(t)) => ids[f.min(t)..=f.max(t)].to_vec(),
                _ => vec![id.to_string()],
            };
        } else if toggle {
            b.anchor = Some(id.to_string());
            if let Some(at) = b.selection.iter().position(|x| x == id) {
                b.selection.remove(at);
            } else {
                b.selection.push(id.to_string());
            }
        } else {
            b.anchor = Some(id.to_string());
            b.selection = vec![id.to_string()];
        }
        self.selected = Some(id.to_string());
        cx.notify();
    }

    pub fn targets(&self) -> Vec<String> {
        if self.mode == Mode::Browse {
            if let Some(survey) = &self.browse.survey {
                return survey.ids.get(survey.focused).into_iter().cloned().collect();
            }
            if !self.browse.selection.is_empty() {
                return self.browse.selection.clone();
            }
        }
        self.selected.iter().cloned().collect()
    }

    pub fn flag(&mut self, flag: &str, cx: &mut Context<Self>) {
        let ids = self.targets();
        self.library.update(cx, |l, cx| l.set_flag(&ids, flag, cx));
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.browse.selection = self.browse.order.clone();
        if self.selected.is_none() {
            self.selected = self.browse.order.first().cloned();
        }
        cx.notify();
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if self.browse.survey.is_some() {
            self.browse.survey = None;
            cx.notify();
            return;
        }
        if self.browse.search_open {
            self.close_search(cx);
            return;
        }
        self.browse.anchor = None;
        self.browse.selection.clear();
        cx.notify();
    }

    // why: arrow keys follow the laid-out grid, so up and down pick the nearest tile in the next row
    pub fn step_focus(&mut self, dx: i32, dy: i32, extend: bool, cx: &mut Context<Self>) {
        if let Some(survey) = self.browse.survey.as_mut() {
            let delta = if dx != 0 { dx } else { dy };
            let next = (survey.focused as i32 + delta).clamp(0, survey.ids.len().saturating_sub(1) as i32) as usize;
            survey.focused = next;
            self.selected = survey.ids.get(next).cloned();
            cx.notify();
            return;
        }
        let ids = self.browse.order.clone();
        let Some(at) = self.selected.as_ref().and_then(|s| ids.iter().position(|x| x == s)) else {
            if let Some(first) = ids.first() {
                self.click_tile(&first.clone(), false, false, cx);
            }
            return;
        };
        let next = if dy == 0 {
            ids.get((at as i64 + i64::from(dx)).clamp(0, ids.len() as i64 - 1) as usize).cloned()
        } else {
            let places = self.browse.grid.places();
            places.get(ids[at].as_str()).copied().and_then(|(top, centre)| {
                ids.iter()
                    .filter_map(|id| places.get(id.as_str()).map(|p| (id, *p)))
                    .filter(|(_, (t, _))| (t - top) * dy as f32 > 1.0)
                    .min_by(|(_, a), (_, b)| {
                        let row = |(t, c): &(f32, f32)| ((t - top) * dy as f32, (c - centre).abs());
                        row(a).partial_cmp(&row(b)).unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|(id, _)| id.clone())
            })
        };
        if let Some(next) = next {
            if extend {
                self.click_tile(&next, true, false, cx);
            } else {
                self.click_tile(&next, false, false, cx);
            }
        }
    }

    fn open_tile_menu(&mut self, id: String, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.browse.selection.contains(&id) {
            self.click_tile(&id, false, false, cx);
        }
        let targets = self.targets();
        let multi = targets.len() >= 2;
        let has_clip = self.batch.clipboard.is_some();
        let state = self.library.read(cx).record(&id).and_then(|r| r.state.clone());
        let cur_rating = state.as_ref().map_or(0, |s| s.rating);
        let cur_label = state.as_ref().and_then(|s| s.label.clone());
        let rating_items = (0u8..=5)
            .map(|r| Entry::Tagged {
                label: if r == 0 { "No rating".into() } else { "★".repeat(r as usize) },
                checked: cur_rating == r,
                tag: 100 + r as usize,
            })
            .collect();
        let mut label_items = vec![Entry::Tagged { label: "None".into(), checked: cur_label.is_none(), tag: 200 }];
        for (i, (key, name)) in LABEL_NAMES.iter().enumerate() {
            label_items.push(Entry::Tagged { label: (*name).into(), checked: cur_label.as_deref() == Some(*key), tag: 201 + i });
        }
        let mut entries = vec![
            Entry::Tagged { label: "Open in Develop".into(), checked: false, tag: 1 },
            Entry::Separator,
            Entry::Tagged { label: "Flag as Pick (P)".into(), checked: state.as_ref().is_some_and(|s| s.flag == "pick"), tag: 2 },
            Entry::Tagged { label: "Flag as Reject (X)".into(), checked: state.as_ref().is_some_and(|s| s.flag == "reject"), tag: 3 },
            Entry::Tagged { label: "Unflag (U)".into(), checked: state.as_ref().is_some_and(|s| s.flag == "none"), tag: 4 },
            Entry::Submenu { label: "Rating".into(), items: rating_items },
            Entry::Submenu { label: "Color Label".into(), items: label_items },
            Entry::Separator,
            Entry::Tagged { label: "Copy Settings (⌘C)".into(), checked: false, tag: 10 },
        ];
        if has_clip {
            entries.push(Entry::Tagged { label: "Paste Settings (⌘V)".into(), checked: false, tag: 11 });
        }
        if multi {
            entries.push(Entry::Tagged { label: "Sync Settings… (⇧⌘S)".into(), checked: false, tag: 12 });
            entries.push(Entry::Tagged { label: "Survey View (N)".into(), checked: false, tag: 13 });
        }
        entries.extend([
            Entry::Separator,
            Entry::Tagged { label: "Export…".into(), checked: false, tag: 20 },
            Entry::Tagged { label: "Show in Finder".into(), checked: false, tag: 21 },
            Entry::Separator,
            Entry::Tagged { label: "Move to Trash (⌘⌫)".into(), checked: false, tag: 30 },
        ]);
        let rx = popup_at(window, at, entries);
        let handle = window.window_handle();
        let me = cx.entity();
        cx.spawn(async move |_, cx| {
            let Ok(Some(tag)) = rx.await else { return };
            let _ = handle.update(cx, |_, window, cx| {
                me.update(cx, |app, cx| match tag {
                    1 => app.open_photo(&id, cx),
                    2 => app.flag("pick", cx),
                    3 => app.flag("reject", cx),
                    4 => app.flag("none", cx),
                    10 => batch::copy_settings(app, cx),
                    11 => batch::paste_settings(app, cx),
                    12 => batch::open_chooser(app, ChooserMode::Sync, cx),
                    13 => app.toggle_survey(cx),
                    20 => export::open(app, window, cx),
                    21 => app.show_in_finder(cx),
                    30 => {
                        let ids = app.targets();
                        batch::trash_photos(app, ids, cx);
                    }
                    100..=105 => app.set_rating((tag - 100) as u8, cx),
                    200 => {
                        let ids = app.targets();
                        app.library.update(cx, |l, cx| l.set_label(&ids, None, cx));
                    }
                    201..=205 => {
                        if let Some((key, _)) = LABEL_NAMES.get(tag - 201) {
                            let ids = app.targets();
                            app.library.update(cx, |l, cx| l.set_label(&ids, Some((*key).to_string()), cx));
                        }
                    }
                    _ => {}
                });
            });
        })
        .detach();
    }

    fn tile(&self, face: Face, focused: bool, selected: bool, cx: &mut Context<Self>) -> AnyElement {
        let me = cx.entity();
        let me_menu = me.clone();
        let id = face.id.clone();
        let id_menu = id.clone();
        let reject = face.flag == "reject";
        let tiles = self.browse.tiles.clone();
        let record_id = id.clone();
        let picture = match (face.image, face.failed) {
            (_, true) => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(4.))
                .bg(theme::surface())
                .text_size(px(11.))
                .text_color(theme::tertiary())
                .child(icon::icon("alert02", px(16.)))
                .child("Couldn't read this file")
                .into_any_element(),
            (Some(image), false) => img(image).size_full().object_fit(ObjectFit::Cover).when(reject, |i| i.opacity(0.35)).into_any_element(),
            (None, false) => div().size_full().bg(theme::surface()).into_any_element(),
        };
        let label_col = face.label.as_deref().and_then(theme::label_color);
        div()
            .id(SharedString::from(format!("tile-{id}")))
            .w(px(face.width))
            .flex()
            .flex_col()
            .gap(px(CAPTION_GAP))
            .on_click(move |event, _, cx| {
                let id = id.clone();
                let modifiers = event.modifiers();
                me.update(cx, |app, cx| {
                    if event.click_count() >= 2 {
                        app.open_photo(&id, cx);
                    } else {
                        app.click_tile(&id, modifiers.shift, modifiers.platform || modifiers.control, cx);
                    }
                })
            })
            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                cx.stop_propagation();
                let id = id_menu.clone();
                me_menu.update(cx, |app, cx| app.open_tile_menu(id, event.position, window, cx));
            })
            .child(
                div()
                    .relative()
                    .h(px(face.row_height))
                    .w_full()
                    .rounded(px(4.))
                    .overflow_hidden()
                    .child(
                        canvas(
                            move |b, _, _| {
                                tiles.borrow_mut().insert(record_id.clone(), b);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(picture)
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if focused {
                                theme::accent()
                            } else if selected {
                                theme::primary()
                            } else {
                                hsla(0.0, 0.0, 1.0, 0.1)
                            })
                            .when(focused || selected, |d| d.border_2()),
                    )
                    .when(selected, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(6.))
                                .left(px(6.))
                                .size(px(18.))
                                .rounded_full()
                                .bg(theme::primary())
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(svg().path("icons/tick02.svg").size(px(12.)).text_color(theme::backdrop())),
                        )
                    }),
            )
            .child(
                div()
                    .h(px(CAPTION))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(11.))
                    .font_features(theme::tabular())
                    .text_color(if focused { theme::accent() } else { theme::tertiary() })
                    .when(focused, |d| d.font_weight(FontWeight::BOLD))
                    .child(format!("▸{}", face.index))
                    .when_some(label_col, |d, col| d.child(div().size(px(6.)).rounded_full().bg(col)))
                    .when(face.rating > 0, |d| d.child(div().text_size(px(9.)).text_color(theme::accent()).child("★".repeat(face.rating as usize))))
                    .when(face.edited, |d| d.child(div().text_size(px(10.)).text_color(theme::label()).child("±")))
                    .when(face.flag == "pick", |d| d.child(icon::icon("flag02", px(12.))))
                    .when(face.flag == "reject", |d| d.child(icon::icon("cancel01", px(12.)))),
            )
            .into_any_element()
    }

    fn day_header(day: &grid::Day, chosen: usize) -> Div {
        div()
            .flex()
            .items_baseline()
            .gap(px(10.))
            .child(div().text_size(px(15.)).font_weight(FontWeight::BOLD).text_color(theme::primary()).child(day.label.clone()))
            .child(div().text_size(px(12.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(format!(
                "{}{}",
                count_label(day.tiles.len()),
                if chosen > 0 { format!(" · {chosen} selected") } else { String::new() }
            )))
    }

    fn shown(&self, section: &Section, header: f32, from: f32, to: f32, cx: &App) -> Shown {
        let library = self.library.read(cx);
        let rows = section.rows_within(header, from, to);
        let rh = section.row_height;
        let faces = section.rows[rows.clone()]
            .iter()
            .map(|range| {
                section.day.tiles[range.clone()]
                    .iter()
                    .filter_map(|tile| Some(face_of(tile, rh, library.record(&tile.id)?, library.picture(&tile.id).map(|p| p.image.clone()))))
                    .collect()
            })
            .collect();
        Shown { rows, faces }
    }

    fn photos_within<'a>(section: &'a Section, header: f32, from: f32, to: f32) -> impl Iterator<Item = &'a String> {
        let rows = section.rows_within(header, from, to);
        section.rows[rows].iter().flat_map(|range| section.day.tiles[range.clone()].iter().map(|t| &t.id))
    }

    fn survey_view(&mut self, left: f32, right: f32, top: f32, cx: &mut Context<Self>) -> AnyElement {
        let Some(survey) = &self.browse.survey else { return Empty.into_any_element() };
        let ids = survey.ids.clone();
        let focused = survey.focused;
        let zoomed = survey.zoomed;
        self.library.update(cx, |l, cx| l.want(&ids, cx));
        let library = self.library.read(cx);
        let cols = match ids.len() {
            0..=2 => 2,
            3..=4 => 2,
            5..=6 => 3,
            _ => 4,
        };
        let me = cx.entity();
        let me_exit = me.clone();
        let me_zoom = me.clone();
        let rows_count = ids.len().div_ceil(cols);
        let mut grid_rows = Vec::new();
        for r in 0..rows_count {
            let mut row_items = Vec::new();
            for c in 0..cols {
                let idx = r * cols + c;
                let Some(id) = ids.get(idx) else {
                    row_items.push(div().flex_1().into_any_element());
                    continue;
                };
                let is_focused = idx == focused;
                let record = library.record(id);
                let img_opt = library.picture(id).map(|p| p.image.clone());
                let rating = record.and_then(|r| r.state.as_ref()).map_or(0, |s| s.rating);
                let flag = record.and_then(|r| r.state.as_ref()).map(|s| s.flag.clone()).unwrap_or_default();
                let label_col = record.and_then(|r| r.state.as_ref()).and_then(|s| s.label.as_deref()).and_then(theme::label_color);
                let name = record.map(|r| r.file.name.clone()).unwrap_or_else(|| id.clone());
                let id_click = id.clone();
                let me_click = me.clone();
                let me_drop = me.clone();
                row_items.push(
                    div()
                        .id(SharedString::from(format!("survey-{idx}")))
                        .flex_1()
                        .h_full()
                        .min_w_0()
                        .min_h_0()
                        .p(px(6.))
                        .rounded(px(8.))
                        .bg(theme::surface())
                        .border_2()
                        .border_color(if is_focused { theme::accent() } else { theme::outline() })
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .cursor_pointer()
                        .on_click(move |event, _, cx| {
                            let id = id_click.clone();
                            me_click.update(cx, |app, cx| {
                                if event.click_count() >= 2 {
                                    app.browse.survey = None;
                                    app.open_photo(&id, cx);
                                } else if let Some(s) = app.browse.survey.as_mut() {
                                    s.focused = idx;
                                    app.selected = Some(id);
                                    cx.notify();
                                }
                            });
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .overflow_hidden()
                                .rounded(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(match img_opt {
                                    Some(image) => img(image)
                                        .size_full()
                                        .object_fit(if zoomed && ids.len() == 2 { ObjectFit::Cover } else { ObjectFit::Contain })
                                        .when(flag == "reject", |i| i.opacity(0.35))
                                        .into_any_element(),
                                    None => div().size_full().bg(theme::track()).into_any_element(),
                                }),
                        )
                        .child(
                            div()
                                .flex_none()
                                .h(px(20.))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .min_w_0()
                                        .when_some(label_col, |d, col| d.child(div().size(px(7.)).rounded_full().bg(col)))
                                        .child(div().truncate().text_size(px(11.)).text_color(theme::label()).child(name))
                                        .when(rating > 0, |d| d.child(div().text_size(px(10.)).text_color(theme::accent()).child("★".repeat(rating as usize))))
                                        .when(flag == "pick", |d| d.child(icon::icon("flag02", px(12.))))
                                        .when(flag == "reject", |d| d.child(icon::icon("cancel01", px(12.)))),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("survey-drop-{idx}")))
                                        .size(px(18.))
                                        .rounded(px(4.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_color(theme::tertiary())
                                        .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                        .on_click(move |_, _, cx| {
                                            me_drop.update(cx, |app, cx| {
                                                if let Some(s) = app.browse.survey.as_mut() {
                                                    s.focused = idx;
                                                }
                                                app.drop_from_survey(cx);
                                            });
                                        })
                                        .child(icon::icon("cancel01", px(11.))),
                                ),
                        )
                        .into_any_element(),
                );
            }
            grid_rows.push(div().flex_1().min_h_0().flex().gap(px(10.)).children(row_items).into_any_element());
        }
        div()
            .id("survey-stage")
            .absolute()
            .left(px(left))
            .right(px(right))
            .top(px(top))
            .bottom_0()
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::primary()).child(format!("Survey · {} photos", ids.len())))
                            .child(div().text_size(px(11.)).text_color(theme::tertiary()).child("P/X flag · 0–5 rate · 6–9 label · ⌫ drop · Esc done")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .when(ids.len() == 2, |d| {
                                d.child(
                                    div()
                                        .id("survey-zoom")
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded_full()
                                        .bg(if zoomed { theme::selected() } else { theme::surface() })
                                        .text_size(px(11.))
                                        .text_color(if zoomed { theme::primary() } else { theme::label() })
                                        .cursor_pointer()
                                        .on_click(move |_, _, cx| {
                                            me_zoom.update(cx, |app, cx| {
                                                if let Some(s) = app.browse.survey.as_mut() {
                                                    s.zoomed = !s.zoomed;
                                                    cx.notify();
                                                }
                                            });
                                        })
                                        .child(if zoomed { "Fit" } else { "Fill 1:1" }),
                                )
                            })
                            .child(
                                div()
                                    .id("survey-done")
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded_full()
                                    .bg(theme::surface())
                                    .hover(|s| s.bg(theme::surface_hover()))
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::primary())
                                    .cursor_pointer()
                                    .on_click(move |_, _, cx| {
                                        me_exit.update(cx, |app, cx| {
                                            app.browse.survey = None;
                                            cx.notify();
                                        });
                                    })
                                    .child("Done"),
                            ),
                    ),
            )
            .child(div().flex_1().min_h_0().flex().flex_col().gap(px(10.)).children(grid_rows))
            .into_any_element()
    }

    fn filter_chips(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let f = self.browse.active_filter();
        if !f.has_secondary() {
            return None;
        }
        let me = cx.entity();
        let mut chips: Vec<AnyElement> = Vec::new();
        let make_chip = |id: &'static str, text: String, clear: Box<dyn Fn(&mut FilmlabApp)>| {
            let me = me.clone();
            div()
                .id(id)
                .px(px(8.))
                .py(px(3.))
                .rounded_full()
                .bg(theme::selected())
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::primary())
                .flex()
                .items_center()
                .gap(px(4.))
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    me.update(cx, |app, cx| {
                        clear(app);
                        cx.notify();
                    });
                })
                .child(text)
                .child(div().text_color(theme::tertiary()).child("×"))
                .into_any_element()
        };
        if !f.query.trim().is_empty() {
            chips.push(make_chip("chip-q", format!("“{}”", f.query.trim()), Box::new(|a| { a.browse.query.clear(); a.browse.search_open = false; a.browse.search_input = None; })));
        }
        if f.min_rating > 0 {
            chips.push(make_chip("chip-r", format!("≥ {}", "★".repeat(f.min_rating as usize)), Box::new(|a| a.browse.min_rating = 0)));
        }
        if let Some(lbl) = &f.label {
            chips.push(make_chip("chip-l", format!("Label: {lbl}"), Box::new(|a| a.browse.label_filter = None)));
        }
        if let Some(ed) = f.edited {
            chips.push(make_chip("chip-e", if ed { "Edited" } else { "Unedited" }.into(), Box::new(|a| a.browse.edited_filter = None)));
        }
        if let Some(st) = &f.stock {
            chips.push(make_chip("chip-s", format!("Film: {st}"), Box::new(|a| a.browse.stock_filter = None)));
        }
        if let Some(cam) = &f.camera {
            chips.push(make_chip("chip-c", cam.clone(), Box::new(|a| a.browse.camera_filter = None)));
        }
        if let Some(lens) = &f.lens {
            chips.push(make_chip("chip-ln", lens.clone(), Box::new(|a| a.browse.lens_filter = None)));
        }
        let me_all = me.clone();
        Some(
            div()
                .flex_none()
                .pb(px(8.))
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(6.))
                .children(chips)
                .child(
                    div()
                        .id("chips-clear")
                        .px(px(8.))
                        .py(px(3.))
                        .rounded_full()
                        .text_size(px(11.))
                        .text_color(theme::tertiary())
                        .cursor_pointer()
                        .hover(|s| s.text_color(theme::primary()))
                        .on_click(move |_, _, cx| {
                            me_all.update(cx, |app, cx| {
                                app.browse.clear_secondary_filters();
                                cx.notify();
                            });
                        })
                        .child("Clear all"),
                )
                .into_any_element(),
        )
    }

    pub fn browse_grid(&mut self, left: f32, right: f32, top: f32, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.browse.survey.is_some() {
            return self.survey_view(left, right, top, cx);
        }
        self.browse.regroup(self.library.read(cx));
        let viewport = window.viewport_size();
        self.browse.grid.reflow(f32::from(viewport.width) - left - right - 2.0 * PAD_X);
        if self.browse.measure_header() {
            window.request_animation_frame();
        }
        self.browse.tiles.borrow_mut().clear();
        let header = self.browse.grid.header();
        let whole = !self.browse.grid.header_known();
        let rh = self.browse.row_height();
        let th = tile_height(rh);
        let height = match f32::from(self.browse.scroll.bounds().size.height) {
            h if h > 0.0 => h,
            _ => f32::from(viewport.height) - top,
        };
        let (from, to) = (self.browse.scrolled(), self.browse.scrolled() + height);
        let selection: HashSet<&str> = self.browse.selection.iter().map(String::as_str).collect();
        let focus = self.selected.clone();
        let (mut visible, mut ahead, mut behind) = (Vec::new(), Vec::new(), Vec::new());
        let mut days: Vec<Drawn> = Vec::new();
        for (at, section) in self.browse.grid.sections().iter().enumerate() {
            let in_window = section.top < to + height && section.top + section.height > from - height;
            if in_window {
                visible.extend(Self::photos_within(section, header, from, to).cloned());
                ahead.extend(Self::photos_within(section, header, to, to + height).cloned());
                behind.extend(Self::photos_within(section, header, from - height, from).cloned());
            }
            let near = section.top < to + GAP_Y && section.top + section.height > from - GAP_Y;
            let shown = (whole || near).then(|| {
                let chosen = section.day.tiles.iter().filter(|t| selection.contains(t.id.as_str())).count();
                (chosen, self.shown(section, header, from - th, to + th, cx))
            });
            days.push(Drawn { at, rows: section.rows.len(), height: section.height, rows_height: section.rows_height(), row_height: section.row_height, shown });
        }
        behind.reverse();
        let mut seen: HashSet<String> = HashSet::new();
        let wanted: Vec<String> = visible.into_iter().chain(ahead).chain(behind).filter(|id| seen.insert(id.clone())).collect();
        self.library.update(cx, |l, cx| l.want(&wanted, cx));
        if whole && !days.is_empty() {
            window.request_animation_frame();
        }
        let mut sections: Vec<AnyElement> = Vec::new();
        for drawn in days {
            let Some((chosen, shown)) = drawn.shown else {
                sections.push(div().flex_none().h(px(drawn.height)).into_any_element());
                continue;
            };
            if drawn.at == 0 {
                self.browse.first_drawn = Some(drawn.rows);
            }
            let head = Self::day_header(&self.browse.grid.days()[drawn.at], chosen);
            let mut lines: Vec<AnyElement> = Vec::new();
            for (row, faces) in shown.rows.clone().zip(shown.faces) {
                let tiles: Vec<AnyElement> = faces
                    .into_iter()
                    .map(|face| {
                        let focused = focus.as_deref() == Some(face.id.as_str());
                        let selected = selection.contains(face.id.as_str());
                        self.tile(face, focused, selected, cx)
                    })
                    .collect();
                lines.push(div().absolute().left_0().right_0().top(px(grid::row_top(row, drawn.row_height))).flex().gap_x(px(GAP_X)).children(tiles).into_any_element());
            }
            sections.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(HEADER_GAP))
                    .pb(px(SECTION_END))
                    .child(head)
                    .child(div().relative().flex_none().w_full().h(px(drawn.rows_height)).children(lines))
                    .into_any_element(),
            );
        }
        let photos = self.library.read(cx).photos.len();
        let has_secondary = self.browse.active_filter().has_secondary();
        let empty = match (photos == 0, sections.is_empty(), has_secondary, self.browse.filter) {
            (false, true, true, _) => Some("No photos match the current filters."),
            (false, true, false, Filter::Picks) => Some("No picks yet. Press P to pick a photo."),
            (false, true, false, Filter::Rejected) => Some("No rejected photos."),
            _ => None,
        };
        let chips = self.filter_chips(cx);
        div()
            .id("grid")
            .absolute()
            .left(px(left))
            .right(px(right))
            .top(px(top))
            .bottom_0()
            .track_scroll(&self.browse.scroll)
            .overflow_y_scroll()
            .px(px(PAD_X))
            .pt(px(PAD_TOP))
            .children(chips)
            .children(sections)
            .when_some(empty, |d, text| d.child(div().pt(px(80.)).flex().justify_center().text_size(px(13.)).text_color(theme::tertiary()).child(text)))
            .into_any_element()
    }

    fn open_filter_menu(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let library = self.library.read(cx);
        let mut stocks = BTreeSet::new();
        let mut cameras = BTreeSet::new();
        let mut lenses = BTreeSet::new();
        for r in &library.photos {
            if let Some(st) = stock_name(r) {
                stocks.insert(st);
            }
            if let Some(p) = &r.probed {
                if let Some(c) = p.facts["meta"]["camera"].as_str().filter(|s| !s.is_empty()) {
                    cameras.insert(c.to_string());
                }
                if let Some(l) = p.facts["meta"]["lens"].as_str().filter(|s| !s.is_empty()) {
                    lenses.insert(l.to_string());
                }
            }
        }
        let stocks: Vec<String> = stocks.into_iter().collect();
        let cameras: Vec<String> = cameras.into_iter().collect();
        let lenses: Vec<String> = lenses.into_iter().collect();
        let b = &self.browse;
        let rating_items = (0u8..=5)
            .map(|r| Entry::Tagged {
                label: if r == 0 { "Any rating".into() } else { format!("≥ {}", "★".repeat(r as usize)) },
                checked: b.min_rating == r,
                tag: 10 + r as usize,
            })
            .collect();
        let mut label_items = vec![Entry::Tagged { label: "Any label".into(), checked: b.label_filter.is_none(), tag: 20 }];
        for (i, (key, name)) in LABEL_NAMES.iter().enumerate() {
            label_items.push(Entry::Tagged { label: (*name).into(), checked: b.label_filter.as_deref() == Some(*key), tag: 21 + i });
        }
        let edited_items = vec![
            Entry::Tagged { label: "Any".into(), checked: b.edited_filter.is_none(), tag: 30 },
            Entry::Tagged { label: "Edited".into(), checked: b.edited_filter == Some(true), tag: 31 },
            Entry::Tagged { label: "Unedited".into(), checked: b.edited_filter == Some(false), tag: 32 },
        ];
        let mut entries = vec![
            Entry::Submenu { label: "Rating".into(), items: rating_items },
            Entry::Submenu { label: "Color Label".into(), items: label_items },
            Entry::Submenu { label: "Edits".into(), items: edited_items },
        ];
        if !stocks.is_empty() {
            let mut items = vec![Entry::Tagged { label: "Any film".into(), checked: b.stock_filter.is_none(), tag: 100 }];
            for (i, st) in stocks.iter().enumerate() {
                items.push(Entry::Tagged { label: st.clone(), checked: b.stock_filter.as_deref() == Some(st.as_str()), tag: 101 + i });
            }
            entries.push(Entry::Submenu { label: "Film Stock".into(), items });
        }
        if !cameras.is_empty() {
            let mut items = vec![Entry::Tagged { label: "Any camera".into(), checked: b.camera_filter.is_none(), tag: 300 }];
            for (i, cam) in cameras.iter().enumerate() {
                items.push(Entry::Tagged { label: cam.clone(), checked: b.camera_filter.as_deref() == Some(cam.as_str()), tag: 301 + i });
            }
            entries.push(Entry::Submenu { label: "Camera".into(), items });
        }
        if !lenses.is_empty() {
            let mut items = vec![Entry::Tagged { label: "Any lens".into(), checked: b.lens_filter.is_none(), tag: 500 }];
            for (i, lens) in lenses.iter().enumerate() {
                items.push(Entry::Tagged { label: lens.clone(), checked: b.lens_filter.as_deref() == Some(lens.as_str()), tag: 501 + i });
            }
            entries.push(Entry::Submenu { label: "Lens".into(), items });
        }
        if b.active_filter().has_secondary() {
            entries.push(Entry::Separator);
            entries.push(Entry::Tagged { label: "Clear All Filters".into(), checked: false, tag: 999 });
        }
        let rx = popup_at(window, at, entries);
        cx.spawn(async move |this, cx| {
            let Ok(Some(tag)) = rx.await else { return };
            let _ = this.update(cx, |app, cx| {
                match tag {
                    10..=15 => app.browse.min_rating = (tag - 10) as u8,
                    20 => app.browse.label_filter = None,
                    21..=25 => app.browse.label_filter = LABEL_NAMES.get(tag - 21).map(|(k, _)| (*k).to_string()),
                    30 => app.browse.edited_filter = None,
                    31 => app.browse.edited_filter = Some(true),
                    32 => app.browse.edited_filter = Some(false),
                    100 => app.browse.stock_filter = None,
                    101..=299 => app.browse.stock_filter = stocks.get(tag - 101).cloned(),
                    300 => app.browse.camera_filter = None,
                    301..=499 => app.browse.camera_filter = cameras.get(tag - 301).cloned(),
                    500 => app.browse.lens_filter = None,
                    501..=699 => app.browse.lens_filter = lenses.get(tag - 501).cloned(),
                    999 => app.browse.clear_secondary_filters(),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn browse_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let library = self.library.read(cx);
        let photos = &library.photos;
        let rev = library.structure_revision();
        let (cached_rev, mut picks, mut rejected) = self.browse.counts.get();
        if cached_rev != rev {
            picks = photos.iter().filter(|r| passes(Filter::Picks, r)).count();
            rejected = photos.iter().filter(|r| passes(Filter::Rejected, r)).count();
            self.browse.counts.set((rev, picks, rejected));
        }
        let filter = self.browse.filter;
        let has_secondary = self.browse.active_filter().has_secondary();
        let me = cx.entity();
        let filters = [(Filter::All, "All", photos.len()), (Filter::Picks, "Picks", picks), (Filter::Rejected, "Rejected", rejected)];
        let sort = self.browse.sort;
        let sorts = [
            (Sort::Newest, "Newest first"),
            (Sort::Oldest, "Oldest first"),
            (Sort::Name, "File name"),
            (Sort::Rating, "Rating"),
            (Sort::Edited, "Recently edited"),
        ];
        let sort_label = sorts.iter().find(|(s, _)| *s == sort).map(|(_, l)| *l).unwrap_or("");
        let pick_me = me.clone();
        let search_me = me.clone();
        let close_search_me = me.clone();
        let filter_me = me.clone();
        let search_input = self.browse.search_input.as_ref().map(|(i, _)| i.clone());
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(div().flex().p(px(2.)).gap(px(2.)).rounded_full().bg(theme::surface()).children(filters.into_iter().map(move |(value, label, count)| {
                let me = me.clone();
                let on = value == filter;
                div()
                    .id(label)
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(4.))
                    .rounded_full()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if on { theme::primary() } else { theme::label() })
                    .when(on, |d| d.bg(theme::fill()))
                    .when(!on, |d| d.cursor_pointer().hover(|s| s.bg(theme::hover())))
                    .on_click(move |_, _, cx| {
                        me.update(cx, |app, cx| {
                            app.browse.filter = value;
                            cx.notify();
                        })
                    })
                    .child(label)
                    .child(div().text_size(px(11.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(count.to_string()))
            })))
            .when_some(self.browse.search_open.then_some(search_input).flatten(), |d, input| {
                d.child(
                    div()
                        .w(px(170.))
                        .h(px(26.))
                        .px(px(8.))
                        .rounded_full()
                        .bg(theme::fill_active())
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(div().flex_1().min_w_0().child(Input::new(&input).appearance(false).bordered(false).focus_bordered(false).text_color(theme::primary())))
                        .child(
                            div()
                                .id("search-clear")
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(theme::tertiary())
                                .on_click(move |_, _, cx| close_search_me.update(cx, |app, cx| app.close_search(cx)))
                                .child("×"),
                        ),
                )
            })
            .when(!self.browse.search_open, |d| {
                d.child(
                    div()
                        .id("search-btn")
                        .size(px(26.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme::secondary())
                        .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                        .on_click(move |_, window, cx| search_me.update(cx, |app, cx| app.focus_search(window, cx)))
                        .child(icon::icon("search01", px(14.))),
                )
            })
            .child(
                div()
                    .id("filter-menu")
                    .px(px(10.))
                    .py(px(4.))
                    .rounded_full()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .bg(if has_secondary { theme::selected() } else { theme::surface() })
                    .text_color(if has_secondary { theme::accent() } else { theme::label() })
                    .hover(|s| s.bg(theme::surface_hover()))
                    .on_click(move |event, window, cx| filter_me.update(cx, |app, cx| app.open_filter_menu(event.position(), window, cx)))
                    .child("Filter ▾"),
            )
            .child(super::controls::Picker::new(
                "sort",
                "Sort",
                sort_label,
                move || sorts.iter().map(|(s, l)| Entry::Item { label: l.to_string(), checked: *s == sort }).collect(),
                move |i, _, cx| {
                    pick_me.update(cx, |app, cx| {
                        app.browse.sort = sorts[i].0;
                        cx.notify();
                    })
                },
            ))
    }

    fn open_folder_menu(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.library.read(cx).folder.clone();
        let recents: Vec<std::path::PathBuf> = preferences::session().recent_folders.into_iter().filter(|p| p.is_dir()).collect();
        let rejected_ids: Vec<String> = self.library.read(cx).photos.iter().filter(|r| passes(Filter::Rejected, r)).map(|r| r.file.id.clone()).collect();
        let mut entries = Vec::new();
        if !recents.is_empty() {
            entries.push(Entry::Header("Recent Folders".into()));
            for (i, path) in recents.iter().enumerate() {
                let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string());
                entries.push(Entry::Tagged { label: name, checked: folder.as_ref() == Some(path), tag: 100 + i });
            }
            entries.push(Entry::Separator);
        }
        entries.push(Entry::Tagged { label: "Open Folder… (⌘O)".into(), checked: false, tag: 1 });
        if folder.as_ref().and_then(|f| f.parent()).is_some() {
            entries.push(Entry::Tagged { label: "Open Enclosing Folder".into(), checked: false, tag: 2 });
        }
        entries.push(Entry::Tagged { label: "Show in Finder".into(), checked: false, tag: 3 });
        if !rejected_ids.is_empty() {
            entries.push(Entry::Separator);
            entries.push(Entry::Tagged { label: format!("Move {} Rejected to Trash…", rejected_ids.len()), checked: false, tag: 4 });
        }
        let rx = popup_at(window, at, entries);
        let handle = window.window_handle();
        let me = cx.entity();
        cx.spawn(async move |_, cx| {
            let Ok(Some(tag)) = rx.await else { return };
            let _ = handle.update(cx, |_, window, cx| {
                me.update(cx, |app, cx| match tag {
                    1 => app.prompt_folder(&OpenFolder, window, cx),
                    2 => {
                        if let Some(parent) = folder.as_ref().and_then(|f| f.parent()).map(std::path::PathBuf::from) {
                            app.open_folder(parent, cx);
                        }
                    }
                    3 => app.show_in_finder(cx),
                    4 => batch::trash_photos(app, rejected_ids.clone(), cx),
                    t if t >= 100 => {
                        if let Some(path) = recents.get(t - 100) {
                            app.open_folder(path.clone(), cx);
                        }
                    }
                    _ => {}
                });
            });
        })
        .detach();
    }

    pub fn browse_rail(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.browse.regroup(self.library.read(cx));
        let cover = self.library.read(cx).photos.iter().find(|r| r.error.is_none()).map(|r| r.file.id.clone());
        if let Some(id) = &cover {
            self.library.update(cx, |l, cx| l.want([id], cx));
        }
        let library = self.library.read(cx);
        let name = library.folder.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let cover = cover.and_then(|id| library.picture(&id).map(|p| p.image.clone()));
        let total = library.photos.len();
        let include_subfolders = library.include_subfolders;
        let subfolders = library.subfolders.clone();
        let days: Vec<DayRow> = self.browse.grid.days().iter().map(|d| DayRow { key: d.key.clone(), label: d.label.clone(), count: d.tiles.len() }).collect();
        let top = self.browse.scroll.top_item();
        let me = cx.entity();
        let me_folder = me.clone();
        let lib_sub = self.library.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(12.))
            .child(div().h(px(28.)).flex().items_center().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::focus()).child("Folder"))
            .child(
                div()
                    .id("folder-card")
                    .h(px(52.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .rounded(px(theme::RADIUS))
                    .bg(theme::fill())
                    .hover(|s| s.bg(theme::fill_active()))
                    .cursor_pointer()
                    .on_click(move |event, window, cx| {
                        me_folder.update(cx, |app, cx| app.open_folder_menu(event.position(), window, cx));
                    })
                    .child(match cover {
                        Some(image) => img(image).w(px(60.)).h(px(40.)).rounded(px(3.)).object_fit(ObjectFit::Cover).into_any_element(),
                        None => div().w(px(60.)).h(px(40.)).rounded(px(3.)).bg(theme::surface()).into_any_element(),
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(theme::primary()).child(name))
                            .child(div().text_size(px(12.)).font_features(theme::tabular()).text_color(theme::label()).child(count_label(total))),
                    )
                    .child(div().flex_none().text_size(px(10.)).text_color(theme::tertiary()).child("▾")),
            )
            .when(!subfolders.is_empty() || include_subfolders, |d| {
                let me_sf = me.clone();
                d.child(Toggle::new("include-subfolders", "Include subfolders", include_subfolders, move |on, _, cx| {
                    lib_sub.update(cx, |l, cx| l.set_include_subfolders(on, cx));
                }))
                .when(!subfolders.is_empty(), |d| {
                    d.child(
                        div()
                            .id("subfolders")
                            .flex_none()
                            .max_h(px(140.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(subfolders.into_iter().enumerate().map(move |(i, sub)| {
                                let me = me_sf.clone();
                                let path = sub.path.clone();
                                div()
                                    .id(SharedString::from(format!("subfolder-{i}")))
                                    .h(px(28.))
                                    .px(px(8.))
                                    .rounded(px(6.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .cursor_pointer()
                                    .text_size(px(12.))
                                    .text_color(theme::label())
                                    .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                                    .on_click(move |_, _, cx| me.update(cx, |app, cx| app.open_folder(path.clone(), cx)))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(icon::icon("folder01", px(13.)))
                                            .child(div().truncate().child(sub.name)),
                                    )
                                    .child(div().flex_none().text_size(px(11.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(sub.photo_count.to_string()))
                            })),
                    )
                })
                .child(div().h(px(1.)).bg(theme::divider()))
            })
            .child(div().id("days").flex_1().min_h_0().overflow_y_scroll().pt(px(4.)).flex().flex_col().gap(px(2.)).children(days.iter().enumerate().map(|(i, day)| {
                let me = me.clone();
                let current = i == top;
                div()
                    .id(SharedString::from(format!("day-{}", day.key)))
                    .h(px(32.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(10.))
                    .rounded(px(6.))
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if current { theme::primary() } else { theme::label() })
                    .when(current, |d| d.bg(theme::surface()))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .on_click(move |_, _, cx| {
                        me.update(cx, |app, cx| {
                            app.browse.scroll.scroll_to_item(i);
                            cx.notify();
                        })
                    })
                    .child(day.label.clone())
                    .child(div().text_size(px(12.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(day.count.to_string()))
            })))
            .into_any_element()
    }

    fn info_rows(record: &PhotoRecord) -> Vec<(&'static str, String)> {
        let facts = record.probed.as_ref().map(|p| p.facts.clone()).unwrap_or_default();
        let meta = &facts["meta"];
        let join = |parts: Vec<Option<String>>| parts.into_iter().flatten().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ");
        let captured = facts["captured"].as_str().unwrap_or("");
        let taken = (captured.len() >= 10).then(|| join(vec![Some(day_label(&captured[..10])), captured.get(11..16).map(String::from)]));
        let camera = meta["camera"].as_str().unwrap_or("").to_string();
        let shutter = meta["shutter"].as_str().unwrap_or("").to_string();
        vec![
            ("File", record.file.name.clone()),
            ("Taken", taken.unwrap_or_default()),
            ("Camera", join(vec![Some(camera), meta["focal_mm"].as_f64().map(|f| format!("{} mm", (f * 10.0).round() / 10.0))])),
            ("Lens", meta["lens"].as_str().unwrap_or("").to_string()),
            (
                "Exposure",
                join(vec![
                    meta["aperture"].as_f64().map(|a| format!("ƒ/{a}")),
                    (!shutter.is_empty()).then(|| if shutter.ends_with('s') { shutter.clone() } else { format!("{shutter} s") }),
                    meta["iso"].as_f64().map(|i| format!("ISO {i}")),
                ]),
            ),
            ("Size", if facts["width"].is_number() { format!("{} × {} px", facts["width"], facts["height"]) } else { String::new() }),
        ]
    }

    pub fn browse_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.batch.is_choosing() {
            return batch::chooser_panel(self, cx);
        }
        let previewed: Vec<String> = self.browse.selection.iter().take(PREVIEW_COUNT).cloned().collect();
        self.library.update(cx, |l, cx| l.want(&previewed, cx));
        let library = self.library.read(cx);
        let selection = &self.browse.selection;
        let total = library.photos.len();
        let count = selection.len();
        let me = cx.entity();
        let flags: HashSet<String> = selection.iter().filter_map(|id| library.record(id)).map(|r| r.state.as_ref().map(|s| s.flag.clone()).unwrap_or_default()).collect();
        let current_flag = (flags.len() == 1).then(|| flags.into_iter().next().unwrap_or_default());
        let ratings: HashSet<u8> = selection.iter().filter_map(|id| library.record(id)).map(|r| r.state.as_ref().map_or(0, |s| s.rating)).collect();
        let current_rating = if ratings.len() == 1 { ratings.into_iter().next().unwrap_or(0) } else { 0 };
        let labels: HashSet<Option<String>> = selection.iter().filter_map(|id| library.record(id)).map(|r| r.state.as_ref().and_then(|s| s.label.clone())).collect();
        let current_label = (labels.len() == 1).then(|| labels.into_iter().next().flatten()).flatten();
        let has_clip = self.batch.clipboard.is_some();
        let thumbs: Vec<AnyElement> = previewed
            .iter()
            .map(|id| match library.picture(id).map(|p| p.image.clone()) {
                Some(image) => img(image).w(px(60.)).h(px(40.)).rounded(px(3.)).object_fit(ObjectFit::Cover).into_any_element(),
                None => div().w(px(60.)).h(px(40.)).rounded(px(3.)).bg(theme::surface()).into_any_element(),
            })
            .collect();
        let focused = self.selected.as_ref().and_then(|id| library.index_of(id).map(|i| (i, library.photos[i].clone())));
        let flag_options = [("pick", "Pick"), ("none", "None"), ("reject", "Reject")];
        let clear = me.clone();
        div()
            .id("browse-panel")
            .size_full()
            .overflow_y_scroll()
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(theme::GAP))
            .child(
                div()
                    .h(px(28.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(6.))
                            .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::focus()).child(if count == 0 { "No selection".to_string() } else { format!("{count} selected") }))
                            .child(div().text_size(px(12.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(format!("of {total}"))),
                    )
                    .when(count > 0, |d| {
                        d.child(
                            div()
                                .id("clear")
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .text_size(px(12.))
                                .text_color(theme::label())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover()))
                                .on_click(move |_, _, cx| clear.update(cx, |app, cx| app.clear_selection(cx)))
                                .child("Clear"),
                        )
                    }),
            )
            .when(count == 0, |d| d.child(div().py(px(6.)).text_size(px(12.)).text_color(theme::tertiary()).child("Click a photo to select it, or press ⌘A to select all.")))
            .when(count > 0, |d| {
                let flag_me = me.clone();
                let star_me = me.clone();
                let lbl_me = me.clone();
                let copy_me = me.clone();
                let paste_me = me.clone();
                let sync_me = me.clone();
                let survey_me = me.clone();
                let trash_me = me.clone();
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .py(px(4.))
                        .children(thumbs)
                        .when(count > PREVIEW_COUNT, |d| {
                            d.child(
                                div()
                                    .flex_1()
                                    .h(px(40.))
                                    .rounded(px(3.))
                                    .bg(theme::surface())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(12.))
                                    .text_color(theme::label())
                                    .child(format!("+{}", count - PREVIEW_COUNT)),
                            )
                        }),
                )
                .child(
                    Segmented::new("flag", flag_options.iter().map(|(v, l)| (SharedString::from(*l), current_flag.as_deref() == Some(*v))).collect(), move |i, _, cx| {
                        let flag = flag_options[i].0;
                        flag_me.update(cx, |app, cx| app.flag(flag, cx))
                    })
                    .label("Flag"),
                )
                .child(
                    div()
                        .h(px(28.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(theme::tertiary()).child("Rating"))
                        .child(div().flex().items_center().gap(px(2.)).children((1u8..=5).map(move |n| {
                            let me = star_me.clone();
                            let lit = n <= current_rating;
                            div()
                                .id(SharedString::from(format!("browse-star-{n}")))
                                .size(px(22.))
                                .rounded(px(5.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_size(px(13.))
                                .text_color(if lit { theme::accent() } else { theme::tertiary() })
                                .hover(|s| s.bg(theme::hover()))
                                .on_click(move |_, _, cx| {
                                    me.update(cx, |app, cx| {
                                        let next = if current_rating == n { 0 } else { n };
                                        app.set_rating(next, cx);
                                    });
                                })
                                .child("★")
                        }))),
                )
                .child(
                    div()
                        .h(px(28.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(theme::tertiary()).child("Label"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .child({
                                    let me = lbl_me.clone();
                                    let on = current_label.is_none();
                                    div()
                                        .id("browse-lbl-none")
                                        .size(px(18.))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .border_1()
                                        .border_color(if on { theme::primary() } else { theme::outline() })
                                        .text_size(px(9.))
                                        .text_color(theme::tertiary())
                                        .on_click(move |_, _, cx| {
                                            me.update(cx, |app, cx| {
                                                let ids = app.targets();
                                                app.library.update(cx, |l, cx| l.set_label(&ids, None, cx));
                                            });
                                        })
                                        .child("×")
                                })
                                .children(LABEL_NAMES.iter().map(move |(key, _)| {
                                    let me = lbl_me.clone();
                                    let on = current_label.as_deref() == Some(*key);
                                    let col = theme::label_color(key).unwrap_or(theme::accent());
                                    div()
                                        .id(SharedString::from(format!("browse-lbl-{key}")))
                                        .size(px(18.))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .border_2()
                                        .border_color(if on { theme::primary() } else { hsla(0., 0., 0., 0.) })
                                        .on_click(move |_, _, cx| {
                                            me.update(cx, |app, cx| app.toggle_label(key, cx));
                                        })
                                        .child(div().size(px(11.)).rounded_full().bg(col))
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("browse-copy")
                                .flex_1()
                                .h(px(28.))
                                .px(px(8.))
                                .rounded(px(theme::RADIUS))
                                .bg(theme::surface())
                                .hover(|s| s.bg(theme::surface_hover()).text_color(theme::primary()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_size(px(12.))
                                .text_color(theme::label())
                                .on_click(move |_, _, cx| copy_me.update(cx, batch::copy_settings))
                                .child("Copy"),
                        )
                        .child(
                            div()
                                .id("browse-paste")
                                .flex_1()
                                .h(px(28.))
                                .px(px(8.))
                                .rounded(px(theme::RADIUS))
                                .bg(theme::surface())
                                .when(has_clip, |d| d.cursor_pointer().hover(|s| s.bg(theme::surface_hover()).text_color(theme::primary())))
                                .when(!has_clip, |d| d.opacity(0.4))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.))
                                .text_color(theme::label())
                                .when(has_clip, |d| d.on_click(move |_, _, cx| paste_me.update(cx, batch::paste_settings)))
                                .child("Paste"),
                        )
                        .when(count >= 2, |d| {
                            d.child(
                                div()
                                    .id("browse-sync")
                                    .flex_1()
                                    .h(px(28.))
                                    .px(px(8.))
                                    .rounded(px(theme::RADIUS))
                                    .bg(theme::surface())
                                    .hover(|s| s.bg(theme::surface_hover()).text_color(theme::primary()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(12.))
                                    .text_color(theme::label())
                                    .on_click(move |_, _, cx| sync_me.update(cx, |app, cx| batch::open_chooser(app, ChooserMode::Sync, cx)))
                                    .child("Sync…"),
                            )
                            .child(
                                div()
                                    .id("browse-survey")
                                    .flex_1()
                                    .h(px(28.))
                                    .px(px(8.))
                                    .rounded(px(theme::RADIUS))
                                    .bg(theme::surface())
                                    .hover(|s| s.bg(theme::surface_hover()).text_color(theme::primary()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_size(px(12.))
                                    .text_color(theme::label())
                                    .on_click(move |_, _, cx| survey_me.update(cx, |app, cx| app.toggle_survey(cx)))
                                    .child("Survey"),
                            )
                        })
                        .child(
                            div()
                                .id("browse-trash")
                                .size(px(28.))
                                .rounded(px(theme::RADIUS))
                                .bg(theme::surface())
                                .hover(|s| s.bg(theme::surface_hover()).text_color(theme::danger()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(theme::tertiary())
                                .on_click(move |_, _, cx| {
                                    trash_me.update(cx, |app, cx| {
                                        let ids = app.targets();
                                        batch::trash_photos(app, ids, cx);
                                    });
                                })
                                .child(icon::icon("delete02", px(14.))),
                        ),
                )
            })
            .when_some(focused, |d, (index, record)| {
                let rows = Self::info_rows(&record);
                d.child(div().h(px(1.)).my(px(6.)).bg(theme::divider())).child(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .h(px(28.))
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::label()).child("Info"))
                                .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).font_features(theme::tabular()).text_color(theme::accent()).child(format!("▸{}", index + 1))),
                        )
                        .children(rows.into_iter().filter(|(_, v)| !v.is_empty()).map(|(label, value)| {
                            div()
                                .h(px(28.))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(div().flex_none().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(theme::tertiary()).child(label))
                                .child(div().min_w_0().truncate().text_size(px(12.)).font_features(theme::tabular()).text_color(theme::label()).child(value))
                        })),
                )
            })
            .into_any_element()
    }
}

async fn analyse_while_idle(this: WeakEntity<FilmlabApp>, cx: &mut AsyncApp) {
    loop {
        let Ok(quiet_left) = this.update(cx, |app, _| app.browse.idle.quiet_left()) else { return };
        if let Some(left) = quiet_left {
            cx.background_executor().timer(left).await;
            continue;
        }
        let Ok(Some(job)) = this.update(cx, |app, cx| app.next_idle_job(cx)) else { break };
        let IdleJob { path, facts, defaults } = job;
        let asked = path.clone();
        let done = cx.background_spawn(async move { crate::depth::prefetch_fast_depth(&asked, &facts, &defaults) }).await;
        let gave_way = matches!(done, Ok(false));
        if let Err(why) = &done {
            eprintln!("idle analysis: {}: {why}", path.display());
        }
        if !gave_way {
            let _ = this.update(cx, |app, _| app.browse.idle.analysed.insert(path));
            continue;
        }
        let Ok(interrupted) = this.update(cx, |app, _| app.browse.idle.quiet_left().is_some()) else { return };
        if !interrupted {
            break;
        }
    }
    let _ = this.update(cx, |app, _| app.browse.idle.finished = true);
}
