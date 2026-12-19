use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::batch::{self, ChooserMode};
use super::glass_layer::GlassLayer;
use super::hud::{HudAction, HudState};
use super::inspector::{Ui, inspector};
use super::tools::{self, Tools};
use super::readout::{CursorReadout, ReadoutSlot};
use super::{browse, export, icon, rail, theme};
use crate::camera::{Rect, Size, Zoom, camera_of, fit_scale, pan_by, zoom_around, zoom_of};
use crate::develop::{Compare, CompareSource, Develop, DisplayFrame, Dropper, FrameLanded, Status, Tool};
use crate::gpu::Gpu;
use crate::library::Library;
use crate::preferences::{self, WindowFrame};
use crate::snapshots::SnapshotStore;
use crate::stocks::{self, Stock};
use crate::viewer::{CompareView, Layer, Scan, Scene, Viewer};

actions!(
    filmlab,
    [
        OpenFolder,
        Undo,
        Redo,
        ShowBrowse,
        ShowDevelop,
        NextPhoto,
        PreviousPhoto,
        ToggleZoom,
        ZoomIn,
        ZoomOut,
        ZoomFit,
        Zoom100,
        Zoom200,
        ToggleBefore,
        ToggleSplit,
        ToggleSideBySide,
        ToggleClipping,
        TogglePanels,
        Quit,
        EditTool,
        CropTool,
        HealTool,
        MasksTool,
        WhiteBalanceDropper,
        AutoTone,
        ResetPhoto,
        RotateLeft,
        RotateRight,
        Export,
        ExportPrevious,
        ToggleRail,
        NewSnapshot,
        CopySettings,
        CopySettingsChoose,
        PasteSettings,
        PastePrevious,
        SyncSettings,
        FocusSearch,
        SurveyView,
        TrashSelected,
        ShowInFinder,
        OpenSettings,
        FlagPick,
        FlagReject,
        Unflag,
        Rate0,
        Rate1,
        Rate2,
        Rate3,
        Rate4,
        Rate5,
        LabelRed,
        LabelYellow,
        LabelGreen,
        LabelBlue,
        SelectAll,
        ClearSelection,
        OpenFocused,
        MoveUp,
        MoveDown,
        ExtendLeft,
        ExtendRight,
        ExtendUp,
        ExtendDown
    ]
);

pub(crate) const TOP: f32 = 56.0;
pub(crate) const MARGIN: f32 = 10.0;
pub(crate) const INSPECTOR: f32 = 304.0;
const RAIL: f32 = 236.0;
const STRIP: f32 = 88.0;
const PINCH_SPEED: f64 = 1.0;
const WHEEL_SPEED: f64 = 0.01;
const CLICK_SLOP: f32 = 4.0;
const UNLOAD_AFTER: std::time::Duration = std::time::Duration::from_secs(5);
const REST_AFTER: std::time::Duration = std::time::Duration::from_secs(30);
const FULL_REST_AFTER: std::time::Duration = std::time::Duration::from_secs(120);
const DEVELOP_THUMB_BUDGET: usize = 8 << 20;
const BOUNDS_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(400);
const RESIZE_SETTLE: std::time::Duration = std::time::Duration::from_millis(70);

static OPEN_URL_QUEUE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static OPEN_URL_TX: Mutex<Option<futures::channel::mpsc::UnboundedSender<Vec<PathBuf>>>> = Mutex::new(None);

pub fn enqueue_open_urls(urls: Vec<String>) {
    let paths: Vec<PathBuf> = urls.into_iter().filter_map(|u| crate::files::file_url_to_path(&u)).collect();
    if paths.is_empty() {
        return;
    }
    if let Ok(tx) = OPEN_URL_TX.lock()
        && let Some(sender) = tx.as_ref()
        && sender.unbounded_send(paths.clone()).is_ok()
    {
        return;
    }
    if let Ok(mut queue) = OPEN_URL_QUEUE.lock() {
        queue.extend(paths);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Browse,
    Develop,
}

type Action = Box<dyn Fn(&mut FilmlabApp, &mut Window, &mut Context<FilmlabApp>)>;

#[derive(Default)]
struct Pushed {
    fit: Option<u64>,
    detail: Option<u64>,
}

struct Drag {
    start: Point<Pixels>,
    camera: crate::camera::Camera,
    moved: bool,
}

pub struct FilmlabApp {
    pub library: Entity<Library>,
    pub develop: Entity<Develop>,
    pub cursor: Entity<CursorReadout>,
    pub readout_slot: ReadoutSlot,
    pub snapshots: Entity<SnapshotStore>,
    pub mode: Mode,
    pub stocks: Vec<Stock>,
    pub ui: Ui,
    pub selected: Option<String>,
    pub tools: Tools,
    pub rail: rail::State,
    pub rail_open: bool,
    pub panels_hidden: bool,
    pub export: export::State,
    pub browse: browse::State,
    pub batch: batch::State,
    pub hud: HudState,
    strip: ScrollHandle,
    viewer: Rc<RefCell<Option<Viewer>>>,
    pushed: Rc<RefCell<Pushed>>,
    scene: Rc<Cell<Option<Scene>>>,
    glass: GlassLayer,
    focus: FocusHandle,
    drag: Option<Drag>,
    split_dragging: bool,
    reopen: Option<String>,
    pending_open_path: Option<PathBuf>,
    last_external_reload: u64,
    unload: Option<Task<()>>,
    rest: Option<Task<()>>,
    bounds_save: Option<Task<()>>,
    renders: u64,
    restored: Option<crate::cache::RestoredFrame>,
    retired: Vec<Arc<RenderImage>>,
    window_size: Option<gpui_kit::Size<Pixels>>,
    resize_settle: Option<Task<()>>,
    viewport_held: bool,
    viewer_mask: Option<tools::masks::ViewerKey>,
    shown_stage: Option<Rect>,
}

impl FilmlabApp {
    pub fn new(gpu: Option<Arc<Gpu>>, window: &mut Window, cx: &mut Context<Self>) -> FilmlabApp {
        let library = cx.new(|_| Library::new());
        let develop = cx.new(|_| Develop::new(library.clone()));
        let snapshots = crate::snapshots::new_store(cx);
        cx.observe(&library, |app: &mut FilmlabApp, library, cx| {
            if let Some(path) = app.pending_open_path.clone()
                && let Some(rec) = library.read(cx).record_by_path(&path)
                && (rec.probed.is_some() || rec.error.is_some())
            {
                let id = rec.file.id.clone();
                let probed = rec.probed.is_some();
                app.pending_open_path = None;
                if probed {
                    app.open_photo(&id, cx);
                }
            }
            if let Some(id) = app.reopen.clone() {
                let record = library.read(cx).record(&id);
                let resolved = record.is_some_and(|r| r.probed.is_some() || r.error.is_some()) || (record.is_none() && !library.read(cx).scanning());
                if resolved {
                    app.reopen = None;
                    if record.is_some_and(|r| r.probed.is_some()) {
                        app.open_photo(&id, cx);
                    } else if app.restored.is_some() {
                        app.set_mode(Mode::Browse, cx);
                    }
                }
            }
            if let Some(open_id) = app.develop.read(cx).photo_id.clone()
                && let Some(&seq) = library.read(cx).external_reloads.get(&open_id)
                && seq > app.last_external_reload
            {
                app.last_external_reload = seq;
                app.develop.update(cx, |d, cx| d.reload_from_library(cx));
            }
            cx.notify();
        })
        .detach();
        cx.observe(&develop, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&develop, |app: &mut FilmlabApp, _, _: &FrameLanded, cx| app.present_landed(cx)).detach();
        cx.observe(&snapshots, |_, _, cx| cx.notify()).detach();
        super::quit::install(&develop, &library, &snapshots, window, cx);
        cx.on_app_quit(|app: &mut FilmlabApp, cx| {
            app.store_last_frame(cx);
            async {}
        })
        .detach();
        crate::glass::cap_gpui_drawables(window);
        let viewer = Rc::new(RefCell::new(gpu.as_deref().and_then(|g| Viewer::new(window, g))));
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let session = preferences::session();
        let mut ui = Ui::default();
        for (k, v) in session.open_sections {
            if let Some(slot) = ui.open.get_mut(k.as_str()) {
                *slot = v;
            }
        }
        let cursor = cx.new(|_| CursorReadout::new(develop.clone()));
        let mut app = FilmlabApp {
            library,
            develop,
            cursor,
            readout_slot: ReadoutSlot::default(),
            snapshots,
            mode: Mode::Browse,
            stocks: Vec::new(),
            ui,
            selected: None,
            tools: Tools::default(),
            rail: rail::State::default(),
            rail_open: session.rail_open.unwrap_or(false),
            panels_hidden: false,
            export: export::State::default(),
            browse: browse::State::default(),
            batch: batch::State::default(),
            hud: HudState::default(),
            strip: ScrollHandle::new(),
            viewer,
            pushed: Rc::default(),
            scene: Rc::default(),
            glass: GlassLayer::default(),
            focus,
            drag: None,
            split_dragging: false,
            reopen: None,
            pending_open_path: None,
            last_external_reload: 0,
            unload: None,
            rest: None,
            bounds_save: None,
            renders: 0,
            restored: None,
            retired: Vec::new(),
            window_size: None,
            resize_settle: None,
            viewport_held: false,
            viewer_mask: None,
            shown_stage: None,
        };
        cx.observe_window_activation(window, |app, window, cx| app.set_active(window.is_window_active(), cx)).detach();
        cx.observe_window_appearance(window, |app, window, cx| {
            app.apply_appearance(window, cx);
        })
        .detach();
        let e2e = ["FILMLAB_E2E", "FILMLAB_BACKGROUND"].iter().any(|k| std::env::var_os(k).is_some());
        if !e2e {
            cx.observe_window_bounds(window, |app, window, cx| {
                let bounds = window.window_bounds();
                let (rect, maximized) = match bounds {
                    WindowBounds::Windowed(b) => (b, false),
                    WindowBounds::Maximized(b) => (b, true),
                    WindowBounds::Fullscreen(b) => (b, true),
                };
                let saved = WindowFrame {
                    x: f32::from(rect.origin.x),
                    y: f32::from(rect.origin.y),
                    width: f32::from(rect.size.width),
                    height: f32::from(rect.size.height),
                    maximized,
                };
                app.bounds_save = Some(cx.spawn(async move |_, cx| {
                    cx.background_executor().timer(BOUNDS_DEBOUNCE).await;
                    preferences::update_session(|s| s.window = Some(saved));
                }));
            })
            .detach();
        }
        if !window.is_window_active() {
            app.set_active(false, cx);
        }
        let (pressure_tx, mut pressure_rx) = futures::channel::mpsc::unbounded::<bool>();
        crate::perf::watch_memory_pressure(move |critical| {
            let _ = pressure_tx.unbounded_send(critical);
        });
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while let Some(critical) = pressure_rx.next().await {
                let alive = this.update(cx, |app, cx| app.on_memory_pressure(critical, cx));
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
        let (url_tx, mut url_rx) = futures::channel::mpsc::unbounded::<Vec<PathBuf>>();
        if let Ok(mut slot) = OPEN_URL_TX.lock() {
            *slot = Some(url_tx);
        }
        let queued_urls = OPEN_URL_QUEUE.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while let Some(paths) = url_rx.next().await {
                let alive = this.update(cx, |app, cx| app.open_external_paths(paths, cx));
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
        // why: the stage size otherwise arrives with the first paint, and a window that isn't drawing (screen locked,
        // hidden, minimised) never paints, so an agent's open_photo would wait for a frame that never comes
        let (stage, _) = app.device_stage(window);
        app.develop.update(cx, |d, _| d.viewport = Size { width: stage.width, height: stage.height });
        let develop = app.develop.downgrade();
        cx.set_global(super::slider::OnRelease(Rc::new(move |cx| {
            let _ = develop.update(cx, |d, cx| d.release(cx));
        })));
        let last_frame = crate::cache::take_last_frame();
        if !queued_urls.is_empty() {
            app.open_external_paths(queued_urls, cx);
        } else if preferences::config().reopen_last_folder
            && let Some((folder, photo)) = preferences::last_session()
        {
            app.reopen = photo.clone();
            app.open_folder_with_priority(folder.clone(), photo.clone(), cx);
            if !e2e
                && let Some(id) = photo
                && let Some(frame) = last_frame.filter(|f| f.photo == folder.join(&id))
            {
                app.selected = Some(id);
                app.restored = Some(frame);
                app.set_mode(Mode::Develop, cx);
            }
        }
        app.rescan_stocks(cx);
        app
    }

    pub fn rescan_stocks(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let scanned = cx.background_spawn(async move { stocks::scan() }).await;
            let _ = this.update(cx, |app, cx| {
                app.stocks = scanned;
                cx.notify();
            });
        })
        .detach();
    }

    pub fn apply_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = preferences::config();
        let system_dark = matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark);
        let light = theme::resolve_light(cfg.appearance, system_dark);
        theme::set_light_chrome(light);
        theme::set_backdrop(cfg.backdrop);
        Theme::change(if light { ThemeMode::Light } else { ThemeMode::Dark }, Some(window), cx);
        let theme_now = Theme::global_mut(cx);
        theme_now.tokens.background = transparent_black().into();
        theme_now.font_family = theme::FONT.into();
        cx.notify();
    }

    pub fn open_external_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some(first) = paths.into_iter().next() else { return };
        if first.is_dir() {
            self.pending_open_path = None;
            self.open_folder(first, cx);
        } else if first.is_file()
            && let Some(parent) = first.parent().map(PathBuf::from)
        {
            if self.library.read(cx).folder.as_ref() == Some(&parent)
                && let Some(rec) = self.library.read(cx).record_by_path(&first)
            {
                let id = rec.file.id.clone();
                if rec.probed.is_some() {
                    self.open_photo(&id, cx);
                    return;
                }
            }
            let priority = first.file_name().map(|n| n.to_string_lossy().to_string());
            self.reopen = None;
            self.pending_open_path = Some(first);
            self.open_folder_with_priority(parent, priority, cx);
        }
    }

    pub fn show_hud(&mut self, text: impl Into<String>, action: Option<HudAction>, cx: &mut Context<Self>) {
        self.hud.show(text, action, cx);
    }

    pub fn run_hud_action(&mut self, action: HudAction, _window: &mut Window, cx: &mut Context<Self>) {
        self.hud.dismiss();
        match action {
            HudAction::UndoBatch => {
                batch::undo_batch(self, cx);
            }
            HudAction::UndoTrash => batch::undo_trash(self, cx),
            HudAction::ChooseCopyGroups => batch::open_chooser(self, ChooserMode::Copy, cx),
        }
    }

    pub fn set_rating(&mut self, rating: u8, cx: &mut Context<Self>) {
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        self.library.update(cx, |l, cx| l.set_rating(&ids, rating, cx));
        let label = if rating == 0 { "Cleared rating".to_string() } else { format!("Rated {} {}", rating, if rating == 1 { "star" } else { "stars" }) };
        self.show_hud(label, None, cx);
    }

    pub fn toggle_label(&mut self, color: &'static str, cx: &mut Context<Self>) {
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        let all_have = ids.iter().all(|id| self.library.read(cx).record(id).and_then(|r| r.state.as_ref()).and_then(|s| s.label.as_deref()) == Some(color));
        let next = (!all_have).then(|| color.to_string());
        self.library.update(cx, |l, cx| l.set_label(&ids, next.clone(), cx));
        let msg = match next {
            Some(c) => format!("Labeled {c}"),
            None => "Cleared label".into(),
        };
        self.show_hud(msg, None, cx);
    }

    pub fn show_in_finder(&mut self, cx: &mut Context<Self>) {
        let path = self
            .selected
            .as_deref()
            .and_then(|id| self.library.read(cx).record(id).map(|r| r.file.path.clone()))
            .or_else(|| self.library.read(cx).folder.clone());
        let Some(path) = path else { return };
        let _ = std::process::Command::new("open").arg("-R").arg(&path).spawn();
    }

    fn set_zoom_scale(&mut self, scale: f64, cx: &mut Context<Self>) {
        if self.mode != Mode::Develop {
            return;
        }
        let d = self.develop.read(cx);
        let camera = zoom_around(d.camera, scale, d.viewport.width / 2.0, d.viewport.height / 2.0, d.native, d.viewport);
        self.show(camera, true, false, cx);
    }

    fn step_zoom(&mut self, factor: f64, cx: &mut Context<Self>) {
        if self.mode != Mode::Develop {
            return;
        }
        let d = self.develop.read(cx);
        let next = (d.camera.scale * factor).clamp(fit_scale(d.native, d.viewport), 4.0);
        let camera = zoom_around(d.camera, next, d.viewport.width / 2.0, d.viewport.height / 2.0, d.native, d.viewport);
        self.show(camera, true, false, cx);
    }

    // why: Develop's decodes and caches (hundreds of MB) are released after a while in Library; reopening a photo
    // decodes its preview again in about a quarter of a second
    pub fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        let prev = self.mode;
        self.mode = mode;
        self.unload = None;
        self.browse_input(cx);
        if mode == Mode::Browse {
            self.retire_restored();
            if prev == Mode::Develop {
                self.tools.masks.reset_transient();
                self.develop.update(cx, |d, cx| d.drop_gpu_views(cx));
            }
            self.unload = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(UNLOAD_AFTER).await;
                let _ = this.update(cx, |app, cx| {
                    if app.mode == Mode::Browse {
                        app.develop.update(cx, |d, cx| d.unload(cx));
                    }
                });
            }));
        } else if prev == Mode::Browse {
            cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |app, cx| {
                    if app.mode == Mode::Develop {
                        app.library.update(cx, |l, cx| l.trim_pictures(DEVELOP_THUMB_BUDGET, cx));
                        crate::perf::collect_current_thread();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    // why: caches and decodes earn their memory while someone is at the window; in the background caches drop after
    // 30 s and any full-size decode after two quiet minutes
    fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if active {
            self.rest = None;
            self.develop.update(cx, |d, cx| d.wake(cx));
            cx.notify();
            return;
        }
        self.rest = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REST_AFTER / 2).await;
                let alive = this.update(cx, |app, cx| {
                    app.library.update(cx, |l, cx| l.trim_pictures(0, cx));
                    if app.mode == Mode::Develop {
                        let rested = app.develop.update(cx, |d, cx| d.rest(REST_AFTER, FULL_REST_AFTER, cx));
                        if rested && let Some(viewer) = app.viewer.borrow_mut().as_mut() {
                            viewer.park(theme::backdrop_rgb());
                            app.viewer_mask = None;
                            let mut pushed = app.pushed.borrow_mut();
                            pushed.fit = None;
                            pushed.detail = None;
                        }
                    } else {
                        crate::library::release_idle_engines();
                        crate::perf::settle_soon();
                    }
                    crate::perf::collect_current_thread();
                });
                if alive.is_err() {
                    return;
                }
            }
        }));
    }

    fn on_memory_pressure(&mut self, critical: bool, cx: &mut Context<Self>) {
        self.library.update(cx, |l, cx| l.trim_pictures(if critical { 0 } else { DEVELOP_THUMB_BUDGET }, cx));
        self.develop.update(cx, |d, cx| d.memory_pressure(critical, cx));
    }

    pub fn open_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.reopen = None;
        self.open_folder_with_priority(folder, None, cx);
    }

    fn open_folder_with_priority(&mut self, folder: PathBuf, priority: Option<String>, cx: &mut Context<Self>) {
        preferences::remember_folder(&folder, None);
        self.set_mode(Mode::Browse, cx);
        self.selected = None;
        self.tools.masks.reset_transient();
        if self.develop.read(cx).photo_id.is_some() {
            self.develop.update(cx, |d, cx| d.unload(cx));
        }
        self.library.update(cx, |library, cx| library.open_with_priority(folder, priority, cx));
    }

    pub(crate) fn prompt_folder(&mut self, _: &OpenFolder, _: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Open".into()) });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(folder) = paths.into_iter().next()
            {
                let _ = this.update(cx, |app, cx| app.open_folder(folder, cx));
            }
        })
        .detach();
    }

    pub fn focus_app(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }

    pub fn open_photo(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(folder) = self.library.read(cx).folder.clone() {
            preferences::remember_folder(&folder, Some(id));
        }
        self.tools.masks.reset_transient();
        if self.restored.as_ref().is_some_and(|_| self.selected.as_deref() != Some(id)) {
            self.retire_restored();
        }
        self.selected = Some(id.to_string());
        self.set_mode(Mode::Develop, cx);
        let id = id.to_string();
        self.develop.update(cx, |d, cx| d.open_photo(&id, cx));
        cx.notify();
    }

    fn retire_restored(&mut self) {
        if let Some(restored) = self.restored.take() {
            self.retired.push(restored.image);
        }
    }

    fn store_last_frame(&self, cx: &App) {
        let d = self.develop.read(cx);
        let Some((id, frame)) = d.committed_fit() else { return };
        let Some(path) = self.library.read(cx).record(id).map(|r| r.file.path.clone()) else { return };
        let rgba = frame.rgba_bytes();
        if rgba.len() == frame.width as usize * frame.height as usize * 4 {
            crate::cache::store_last_frame(&path, frame.width, frame.height, rgba);
            crate::files::flush_writes();
        }
    }

    fn restored_layer(&self, window: &Window) -> Option<impl IntoElement> {
        let restored = self.restored.as_ref()?;
        let (stage, s) = self.device_stage(window);
        let native = (f64::from(restored.width), f64::from(restored.height));
        let viewport = Size { width: stage.width, height: stage.height };
        let r = crate::camera::rect_of(camera_of(Zoom::Fit, native, viewport), crate::camera::WHOLE, native, viewport);
        Some(
            img(restored.image.clone())
                .absolute()
                .left(px(((stage.x + r.x) / s) as f32))
                .top(px(((stage.y + r.y) / s) as f32))
                .w(px((r.width / s) as f32))
                .h(px((r.height / s) as f32)),
        )
    }

    fn settle_viewport(&mut self, window: &Window, viewport: Size, cx: &mut Context<Self>) -> bool {
        let window_size = window.viewport_size();
        let resized = self.window_size.replace(window_size).is_some_and(|was| was != window_size);
        let d = self.develop.read(cx);
        let changed = d.viewport != Size { width: viewport.width.round(), height: viewport.height.round() };
        let holdable = changed && d.fit.is_some() && !self.is_zoomed(cx);
        if !holdable || !(resized || self.resize_settle.is_some()) {
            self.resize_settle = None;
            return false;
        }
        if resized {
            self.resize_settle = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(RESIZE_SETTLE).await;
                let _ = this.update(cx, |app, cx| {
                    app.resize_settle = None;
                    cx.notify();
                });
            }));
        }
        true
    }

    fn shown_camera(&self, window: &Window, cx: &App) -> crate::camera::Camera {
        let d = self.develop.read(cx);
        if !self.viewport_held {
            return d.camera;
        }
        let (stage, _) = self.device_stage(window);
        camera_of(Zoom::Fit, d.native, Size { width: stage.width, height: stage.height })
    }

    fn step_photo(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.mode == Mode::Browse {
            self.step_focus(by as i32, 0, false, cx);
            return;
        }
        let library = self.library.read(cx);
        let Some(current) = self.selected.as_ref().and_then(|id| library.index_of(id)) else { return };
        let next = current as isize + by;
        let Some(record) = (next >= 0).then(|| library.photos.get(next as usize)).flatten() else { return };
        let id = record.file.id.clone();
        if self.mode == Mode::Develop {
            self.open_photo(&id, cx);
        } else {
            self.selected = Some(id);
            cx.notify();
        }
    }

    fn left(&self) -> f32 {
        if self.panels_hidden {
            MARGIN
        } else if self.rail_open {
            RAIL + 2.0 * MARGIN
        } else {
            MARGIN
        }
    }

    fn right_inset(&self) -> f32 {
        if self.panels_hidden { MARGIN } else { INSPECTOR + 2.0 * MARGIN }
    }

    fn bottom_inset(&self) -> f32 {
        if self.panels_hidden { MARGIN } else { STRIP + 2.0 * MARGIN }
    }

    pub(crate) fn stage(&self, window: &Window) -> Rect {
        let v = window.viewport_size();
        let (w, h) = (f32::from(v.width), f32::from(v.height));
        let x = self.left();
        let y = TOP + MARGIN;
        Rect {
            x: f64::from(x),
            y: f64::from(y),
            width: f64::from((w - x - self.right_inset()).max(1.0)),
            height: f64::from((h - y - self.bottom_inset()).max(1.0)),
        }
    }

    /// How many times the editor has been rebuilt; a cached frame reused as it was doesn't count.
    pub fn renders(&self) -> u64 {
        self.renders
    }

    /// The whole photo as shown, in window points, with its size in the pixels it covers. Tool overlays lay out in
    /// this box: at Fit its pixels are the frame's, and zoomed in they are the device pixels of the zoomed photo,
    /// most of it beyond the stage.
    pub fn fit_frame(&self, window: &Window, cx: &App) -> Option<(Bounds<Pixels>, (u32, u32))> {
        let d = self.develop.read(cx);
        let frame = d.fit.as_ref()?;
        let (stage, s) = self.device_stage(window);
        let r = crate::camera::rect_of(self.shown_camera(window, cx), frame.region, d.native, Size { width: stage.width, height: stage.height });
        let origin = point(px(((stage.x + r.x) / s) as f32), px(((stage.y + r.y) / s) as f32));
        let zoomed = !self.viewport_held && self.is_zoomed(cx);
        let pixels = if zoomed { (r.width.round() as u32, r.height.round() as u32) } else { (frame.width, frame.height) };
        // why: a draft drawn mid-drag has half the pixels but fills the same box
        let (w, h) = if zoomed || d.drafting() || self.viewport_held { (r.width, r.height) } else { (f64::from(frame.width), f64::from(frame.height)) };
        let size = size(px((w / s) as f32), px((h / s) as f32));
        Some((Bounds::new(origin, size), pixels))
    }

    fn device_stage(&self, window: &Window) -> (Rect, f64) {
        let s = f64::from(window.scale_factor());
        let r = self.stage(window);
        (Rect { x: r.x * s, y: r.y * s, width: (r.width * s).round(), height: (r.height * s).round() }, s)
    }

    fn device_point(&self, p: Point<Pixels>, window: &Window) -> (f64, f64) {
        let (stage, s) = self.device_stage(window);
        (f64::from(f32::from(p.x)) * s - stage.x, f64::from(f32::from(p.y)) * s - stage.y)
    }

    fn show(&mut self, camera: crate::camera::Camera, animate: bool, gesture: bool, cx: &mut Context<Self>) {
        self.develop.update(cx, |d, cx| {
            let zoom = zoom_of(camera, d.native, d.viewport);
            d.set_zoom(zoom, animate, gesture, cx);
        });
    }

    pub fn is_zoomed(&self, cx: &App) -> bool {
        let d = self.develop.read(cx);
        d.camera.scale > fit_scale(d.native, d.viewport) * 1.001
    }

    fn on_pinch(&mut self, event: &PinchEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (x, y) = self.device_point(event.position, window);
        let d = self.develop.read(cx);
        let scale = d.camera.scale * (1.0 + f64::from(event.delta) * PINCH_SPEED);
        let camera = zoom_around(d.camera, scale, x, y, d.native, d.viewport);
        self.show(camera, false, true, cx);
    }

    fn on_scroll(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        let s = f64::from(window.scale_factor());
        let delta = event.delta.pixel_delta(px(16.));
        let (dx, dy) = (f64::from(f32::from(delta.x)), f64::from(f32::from(delta.y)));
        let d = self.develop.read(cx);
        if event.modifiers.platform || event.modifiers.control {
            let (x, y) = self.device_point(event.position, window);
            let step = (-dy).clamp(-60.0, 60.0);
            let camera = zoom_around(d.camera, d.camera.scale * (-step * WHEEL_SPEED).exp(), x, y, d.native, d.viewport);
            self.show(camera, false, true, cx);
        } else if self.is_zoomed(cx) {
            let camera = pan_by(d.camera, dx * s, dy * s, d.native, d.viewport);
            self.show(camera, false, true, cx);
        }
    }

    fn fit_uv_at(&self, pos: Point<Pixels>, window: &Window, cx: &App) -> Option<(f64, f64)> {
        let (frame, _) = self.fit_frame(window, cx)?;
        let w = f32::from(frame.size.width);
        let h = f32::from(frame.size.height);
        if w <= 1.0 || h <= 1.0 {
            return None;
        }
        let u = f64::from((f32::from(pos.x) - f32::from(frame.origin.x)) / w);
        let v = f64::from((f32::from(pos.y) - f32::from(frame.origin.y)) / h);
        ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some((u, v))
    }

    fn on_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.develop.read(cx).tool != crate::develop::Tool::Edit {
            return;
        }
        if let Some(dropper) = self.develop.read(cx).dropper {
            if let Some((u, v)) = self.fit_uv_at(event.position, window, cx) {
                self.develop.update(cx, |d, cx| {
                    d.dropper = None;
                    cx.notify();
                });
                let me = cx.entity();
                match dropper {
                    Dropper::WhiteBalance => {
                        self.develop.update(cx, |d, cx| {
                            d.run_async_command(
                                "develop.wbPick",
                                serde_json::json!({"x": u, "y": v}),
                                "White balance",
                                "wb.pick",
                                move |res, cx| {
                                    me.update(cx, |app, cx| match res {
                                        Ok(_) => app.show_hud("White balance sampled", None, cx),
                                        Err(e) => app.show_hud(format!("WB pick failed: {e}"), None, cx),
                                    });
                                },
                                cx,
                            );
                        });
                    }
                    Dropper::PointColor => {
                        self.develop.update(cx, |d, cx| {
                            d.run_async_command(
                                "pointColor.pick",
                                serde_json::json!({"x": u, "y": v}),
                                "Point color sample",
                                "pointColor.pick",
                                move |res, cx| {
                                    me.update(cx, |app, cx| match res {
                                        Ok(_) => {
                                            let count = app.develop.read(cx).settings.as_ref().map_or(0, |s| s.point_colors.len());
                                            if count > 0 {
                                                app.ui.point_color_index = count - 1;
                                            }
                                            app.show_hud("Sampled point color", None, cx);
                                        }
                                        Err(e) => app.show_hud(format!("Sample failed: {e}"), None, cx),
                                    });
                                },
                                cx,
                            );
                        });
                    }
                }
            }
            return;
        }
        if self.develop.read(cx).compare == Compare::Split
            && let Some((frame, _)) = self.fit_frame(window, cx)
        {
            let split_x = f32::from(frame.origin.x) + f32::from(frame.size.width) * self.develop.read(cx).split_pos;
            if (f32::from(event.position.x) - split_x).abs() <= 14.0 {
                if event.click_count >= 2 {
                    self.develop.update(cx, |d, cx| d.set_split_pos(0.5, cx));
                } else {
                    self.split_dragging = true;
                }
                return;
            }
        }
        self.drag = Some(Drag { start: event.position, camera: self.develop.read(cx).camera, moved: false });
    }

    fn on_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.split_dragging {
            if event.pressed_button != Some(MouseButton::Left) {
                self.split_dragging = false;
                return;
            }
            if let Some((frame, _)) = self.fit_frame(window, cx) {
                let w = f32::from(frame.size.width).max(1.0);
                let pos = (f32::from(event.position.x) - f32::from(frame.origin.x)) / w;
                self.develop.update(cx, |d, cx| d.set_split_pos(pos, cx));
            }
            return;
        }
        let uv = self.fit_uv_at(event.position, window, cx);
        self.cursor.update(cx, |c, cx| c.point_at(uv, cx));
        let zoomed = self.is_zoomed(cx);
        let Some(drag) = self.drag.as_mut() else { return };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        let delta = event.position - drag.start;
        if !drag.moved && f32::from(delta.x).hypot(f32::from(delta.y)) < CLICK_SLOP {
            return;
        }
        drag.moved = true;
        if !zoomed {
            return;
        }
        let s = f64::from(window.scale_factor());
        let start = drag.camera;
        let d = self.develop.read(cx);
        let camera = pan_by(start, f64::from(f32::from(delta.x)) * s, f64::from(f32::from(delta.y)) * s, d.native, d.viewport);
        self.show(camera, false, true, cx);
    }

    fn on_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.split_dragging {
            self.split_dragging = false;
            return;
        }
        let Some(drag) = self.drag.take() else { return };
        if drag.moved {
            return;
        }
        if self.is_zoomed(cx) {
            self.develop.update(cx, |d, cx| d.set_zoom(Zoom::Fit, true, false, cx));
            return;
        }
        let (x, y) = self.device_point(event.position, window);
        let d = self.develop.read(cx);
        let camera = zoom_around(d.camera, 1.0, x, y, d.native, d.viewport);
        self.show(camera, true, false, cx);
    }

    fn toggle_zoom(&mut self, _: &ToggleZoom, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_zoomed(cx) {
            self.develop.update(cx, |d, cx| d.set_zoom(Zoom::Fit, true, false, cx));
        } else {
            let d = self.develop.read(cx);
            let camera = zoom_around(d.camera, 1.0, d.viewport.width / 2.0, d.viewport.height / 2.0, d.native, d.viewport);
            self.show(camera, true, false, cx);
        }
    }

    fn sync_viewer(&self, viewer: &mut Viewer, d: &Develop) -> Option<Scan> {
        let mut pushed = self.pushed.borrow_mut();
        let pushed = &mut *pushed;
        let develop_mode = self.mode == Mode::Develop;
        if develop_mode {
            viewer.unpark();
        } else {
            viewer.park(theme::browse_background_rgb());
            pushed.fit = None;
            pushed.detail = None;
        }
        for (layer, frame) in [(Layer::Fit, &d.fit), (Layer::Detail, &d.detail)] {
            let frame = frame.as_ref().filter(|_| develop_mode);
            let id = frame.map(|f| f.id);
            let slot = if layer == Layer::Fit { &mut pushed.fit } else { &mut pushed.detail };
            if *slot != id {
                *slot = id;
                viewer.show(layer, frame.map(|f: &Arc<DisplayFrame>| &**f));
                viewer.mark_input(d.last_input());
            }
        }
        let scan_frame = develop_mode.then(|| d.depth_scan_frame()).flatten();
        viewer.set_depth(scan_frame.as_ref().and_then(|s| s.depth_encoded.as_deref()));
        viewer.set_before(scan_frame.as_ref().and_then(|s| s.before.as_deref()));
        viewer.set_compare(develop_mode.then_some(d.compare_fit.as_deref()).flatten());
        scan_frame.map(|s| s.scan)
    }

    fn push_frames(&self, window: &Window, cx: &App) -> Option<Scene> {
        let d = self.develop.read(cx);
        let mut viewer = self.viewer.borrow_mut();
        let scan = self.sync_viewer(viewer.as_mut()?, d);
        let develop_mode = self.mode == Mode::Develop;
        let (stage, s) = self.device_stage(window);
        let v = window.viewport_size();
        let compare = match d.compare {
            Compare::Split => CompareView::Split(d.split_pos),
            Compare::SideBySide => CompareView::SideBySide,
            Compare::After | Compare::Before => CompareView::Normal,
        };
        let scene = Scene {
            camera: self.shown_camera(window, cx),
            native: d.native,
            stage,
            drawable: ((f64::from(f32::from(v.width)) * s).round() as u32, (f64::from(f32::from(v.height)) * s).round() as u32),
            background: theme::backdrop_rgb(),
            scan,
            compare,
            clipping: if develop_mode { d.clipping_flags() } else { 0 },
        };
        self.scene.set(Some(scene));
        Some(scene)
    }

    // why: a frame whose shape matches the one it replaces changes nothing the editor lays out, so the viewer shows
    // it straight away in the last scene drawn, without rebuilding the editor around it
    fn present_landed(&mut self, cx: &mut Context<Self>) {
        let scene = self.scene.get().filter(|_| self.mode == Mode::Develop);
        let mut viewer = self.viewer.borrow_mut();
        let (Some(scene), Some(viewer)) = (scene, viewer.as_mut()) else {
            cx.notify();
            return;
        };
        self.sync_viewer(viewer, self.develop.read(cx));
        viewer.draw(scene);
    }

    fn masks_on_viewer(&self, cx: &App) -> bool {
        self.mode == Mode::Develop && self.develop.read(cx).tool == Tool::Masks && self.viewer.borrow().is_some()
    }

    /// Hands the masks tool's hover matte or live brush stroke to the viewer's shader, uploading it only when it
    /// changes and, with `draw`, showing it at once without rebuilding the editor; leaving Masks or Develop takes it
    /// away. Returns whether the viewer is the one drawing them.
    pub fn sync_viewer_mask(&mut self, cx: &App, draw: bool) -> bool {
        let on_viewer = self.masks_on_viewer(cx);
        tools::masks::show_on_viewer(&mut self.tools.masks, on_viewer);
        let wanted = tools::masks::viewer_mask(&mut self.tools.masks, self.develop.read(cx));
        let key = wanted.as_ref().map(|mask| mask.key);
        if key == self.viewer_mask {
            return on_viewer;
        }
        let mut viewer = self.viewer.borrow_mut();
        let Some(viewer) = viewer.as_mut() else { return false };
        viewer.set_hover_mask(wanted.map(|mask| (mask.width, mask.height, mask.coverage)));
        self.viewer_mask = key;
        if draw && let Some(scene) = self.scene.get().filter(|_| self.mode == Mode::Develop) {
            viewer.draw(scene);
        }
        on_viewer
    }

    /// Whether a window point is over the stage, where the photo shows rather than a panel.
    pub fn on_stage(&self, p: Point<Pixels>) -> bool {
        let (x, y) = (f64::from(f32::from(p.x)), f64::from(f32::from(p.y)));
        self.shown_stage.is_none_or(|stage| x >= stage.x && y >= stage.y && x <= stage.x + stage.width && y <= stage.y + stage.height)
    }

    fn top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let me = cx.entity();
        let library = self.library.read(cx);
        let develop = self.develop.read(cx);
        let title: SharedString = match self.mode {
            Mode::Browse => library.folder.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Filmlab".into()).into(),
            Mode::Develop => develop.photo_id.clone().or_else(|| self.selected.clone()).unwrap_or_default().into(),
        };
        let mode = self.mode;
        let tab = |label: &'static str, which: Mode, me: Entity<FilmlabApp>| {
            div()
                .id(label)
                .px(px(12.))
                .py(px(4.))
                .rounded_full()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .text_color(if mode == which { theme::primary() } else { theme::secondary() })
                .when(mode == which, |d| d.bg(theme::selected()))
                .on_click(move |_, _, cx| {
                    me.update(cx, |app, cx| {
                        app.set_mode(which, cx);
                        if which == Mode::Develop
                            && app.develop.read(cx).photo_id.is_none()
                            && let Some(id) = app.selected.clone()
                        {
                            app.open_photo(&id, cx);
                        }
                        cx.notify();
                    })
                })
                .child(label)
        };
        let button = |id: &'static str, glyph: &'static str, enabled: bool, action: Action, me: Entity<FilmlabApp>| {
            div()
                .id(id)
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(theme::hover())))
                .when(!enabled, |d| d.opacity(0.35))
                .when(enabled, |d| d.on_click(move |_, window, cx| me.update(cx, |app, cx| action(app, window, cx))))
                .child(icon::small(glyph))
        };
        let can_undo = develop.cursor > 0;
        let can_redo = develop.cursor + 1 < develop.history.len();
        let compare = develop.compare;
        let compare_label = match compare {
            Compare::After => "After",
            Compare::Before => "Before",
            Compare::Split => "Split",
            Compare::SideBySide => "Side by side",
        };
        let compare_on = compare != Compare::After;
        let failed = library.saving == crate::library::Saving::Failed;
        let dev_meta = (mode == Mode::Develop)
            .then(|| develop.photo_id.as_deref().and_then(|id| library.record(id)).and_then(|r| r.state.as_ref()).map(|s| (s.rating, s.label.clone())))
            .flatten();
        self.glass
            .pane("top", 20.0)
            .occlude()
            .absolute()
            .top(px(MARGIN))
            .left(px(84.))
            .right(px(MARGIN))
            .h(px(TOP - MARGIN))
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(10.))
            .child(div().flex().p(px(2.)).rounded_full().bg(theme::track()).child(tab("Library", Mode::Browse, me.clone())).child(tab("Develop", Mode::Develop, me.clone())))
            // why: the agent and a failed save share the title's stretch, taking room from the title alone, so the
            // toolbar and buttons never move when they come and go; saving itself is shown in History
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().min_w_0().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::primary()).truncate().child(title))
                    .when_some(dev_meta, |d, (rating, label)| {
                        let me_stars = me.clone();
                        let me_label = me.clone();
                        d.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .when_some(label.as_deref().and_then(theme::label_color), |d, col| {
                                    d.child(
                                        div()
                                            .id("dev-label-dot")
                                            .size(px(8.))
                                            .rounded_full()
                                            .bg(col)
                                            .cursor_pointer()
                                            .on_click(move |_, _, cx| me_label.update(cx, |app, cx| app.library.update(cx, |l, cx| l.set_label(&app.targets(), None, cx)))),
                                    )
                                })
                                .child(
                                    div().flex().items_center().gap(px(1.)).children((1u8..=5).map(move |n| {
                                        let me = me_stars.clone();
                                        let lit = n <= rating;
                                        div()
                                            .id(SharedString::from(format!("dev-star-{n}")))
                                            .px(px(1.))
                                            .text_size(px(11.))
                                            .cursor_pointer()
                                            .text_color(if lit { theme::accent() } else { theme::tertiary() })
                                            .on_click(move |_, _, cx| {
                                                me.update(cx, |app, cx| {
                                                    let next = if rating == n { 0 } else { n };
                                                    app.set_rating(next, cx);
                                                });
                                            })
                                            .child("★")
                                    })),
                                ),
                        )
                    })
                    .child(div().flex_1())
                    .when(failed, |d| d.child(div().flex_none().text_size(px(12.)).text_color(theme::danger()).child("Couldn't save")))
                    .when_some(crate::mcp::presence(), |d, presence| d.child(super::agent::pill(presence))),
            )
            .when(mode == Mode::Browse && library.folder.is_some(), |d| d.child(div().flex_none().child(self.browse_toolbar(cx))))
            .child(button("open", "folder-open", true, Box::new(|app, window, cx| app.prompt_folder(&OpenFolder, window, cx)), me.clone()))
            .child(button("export", "download04", true, Box::new(export::open), me.clone()))
            .when(mode == Mode::Develop, |d| {
                let rail_open = self.rail_open;
                let me_cmp = me.clone();
                let me_menu = me.clone();
                d.child(button("undo", "undo02", can_undo, Box::new(|app, _, cx| app.develop.update(cx, |d, cx| d.undo(cx))), me.clone()))
                    .child(button("redo", "redo02", can_redo, Box::new(|app, _, cx| app.develop.update(cx, |d, cx| d.redo(cx))), me.clone()))
                    .child(
                        div()
                            .id("history-toggle")
                            .size(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .text_color(if rail_open { theme::primary() } else { theme::secondary() })
                            .when(rail_open, |d| d.bg(theme::selected()))
                            .when(!rail_open, |d| d.hover(|s| s.bg(theme::hover())))
                            .on_click({
                                let me = me.clone();
                                move |_, _, cx| {
                                    me.update(cx, |app, cx| {
                                        app.rail_open = !app.rail_open;
                                        let open = app.rail_open;
                                        preferences::update_session(|s| s.rail_open = Some(open));
                                        cx.notify();
                                    })
                                }
                            })
                            .child(icon::icon("clock01", px(15.))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .rounded_full()
                            .bg(if compare_on { theme::selected() } else { theme::surface() })
                            .child(
                                div()
                                    .id("before")
                                    .pl(px(10.))
                                    .pr(px(4.))
                                    .py(px(4.))
                                    .rounded_l_full()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .cursor_pointer()
                                    .text_color(if compare_on { theme::accent() } else { theme::secondary() })
                                    .hover(|s| s.bg(theme::hover()))
                                    .on_click(move |_, _, cx| {
                                        me_cmp.update(cx, |app, cx| {
                                            app.develop.update(cx, |d, cx| {
                                                let next = if d.compare == Compare::After { Compare::Before } else { Compare::After };
                                                d.set_compare(next, cx);
                                            });
                                        });
                                    })
                                    .child(compare_label),
                            )
                            .child(
                                div()
                                    .id("before-menu")
                                    .pl(px(2.))
                                    .pr(px(8.))
                                    .py(px(4.))
                                    .rounded_r_full()
                                    .text_size(px(10.))
                                    .cursor_pointer()
                                    .text_color(if compare_on { theme::accent() } else { theme::tertiary() })
                                    .hover(|s| s.bg(theme::hover()))
                                    .on_click(move |event, window, cx| {
                                        me_menu.update(cx, |app, cx| app.open_compare_menu(event.position(), window, cx));
                                    })
                                    .child("▾"),
                            ),
                    )
            })
    }
}

impl FilmlabApp {
    fn thumb(&self, id: &str, image: Option<Arc<RenderImage>>, selected: bool, edge: f32, cx: &mut Context<Self>) -> Stateful<Div> {
        let me = cx.entity();
        let me_menu = me.clone();
        let open = id.to_string();
        let id_menu = id.to_string();
        let (label_col, flag) = self
            .library
            .read(cx)
            .record(id)
            .and_then(|r| r.state.as_ref())
            .map(|s| (s.label.as_deref().and_then(theme::label_color), s.flag.clone()))
            .unwrap_or((None, String::new()));
        let rejected = flag == "reject";
        div()
            .id(SharedString::from(format!("thumb-{id}")))
            .relative()
            .size(px(edge))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.))
            .p(px(4.))
            .cursor_pointer()
            .when(selected, |d| d.bg(theme::selected()))
            .when(!selected, |d| d.hover(|s| s.bg(theme::hover())))
            .on_click(move |event, _, cx| {
                let open = open.clone();
                me.update(cx, |app, cx| {
                    if event.click_count() >= 2 || app.mode == Mode::Develop {
                        app.open_photo(&open, cx);
                    } else {
                        app.selected = Some(open);
                        cx.notify();
                    }
                })
            })
            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                cx.stop_propagation();
                let target_id = id_menu.clone();
                let me = me_menu.clone();
                use crate::menu::{Entry, popup_at};
                let entries = vec![
                    Entry::Tagged { label: "Flag as Pick".into(), checked: flag == "pick", tag: 1 },
                    Entry::Tagged { label: "Flag as Reject".into(), checked: flag == "reject", tag: 2 },
                    Entry::Tagged { label: "Unflag".into(), checked: flag == "none", tag: 3 },
                    Entry::Separator,
                    Entry::Tagged { label: "Copy Settings".into(), checked: false, tag: 10 },
                    Entry::Tagged { label: "Paste Settings".into(), checked: false, tag: 11 },
                    Entry::Separator,
                    Entry::Tagged { label: "Show in Finder".into(), checked: false, tag: 20 },
                    Entry::Tagged { label: "Move to Trash".into(), checked: false, tag: 30 },
                ];
                let rx = popup_at(window, event.position, entries);
                cx.spawn(async move |cx| {
                    let Ok(Some(tag)) = rx.await else { return };
                    me.update(cx, |app, cx| match tag {
                        1 => app.library.update(cx, |l, cx| l.set_flag(std::slice::from_ref(&target_id), "pick", cx)),
                        2 => app.library.update(cx, |l, cx| l.set_flag(std::slice::from_ref(&target_id), "reject", cx)),
                        3 => app.library.update(cx, |l, cx| l.set_flag(std::slice::from_ref(&target_id), "none", cx)),
                        10 => {
                            if let Some(state) = app.library.read(cx).record(&target_id).and_then(|r| r.state.clone()) {
                                let groups = preferences::config().copy_groups;
                                app.batch.clipboard = Some(batch::Clipboard {
                                    source_id: target_id.clone(),
                                    settings: state.settings.clone(),
                                    film: state.film(),
                                    groups,
                                });
                                app.show_hud("Copied settings", Some(HudAction::ChooseCopyGroups), cx);
                            }
                        }
                        11 => {
                            if let Some(clip) = app.batch.clipboard.clone() {
                                batch::apply_settings_to(app, &clip.settings, clip.film.as_ref(), &clip.groups, std::slice::from_ref(&target_id), "Paste settings", cx);
                            }
                        }
                        20 => {
                            if let Some(path) = app.library.read(cx).record(&target_id).map(|r| r.file.path.clone()) {
                                let _ = std::process::Command::new("open").arg("-R").arg(&path).spawn();
                            }
                        }
                        30 => batch::trash_photos(app, vec![target_id.clone()], cx),
                        _ => {}
                    });
                })
                .detach();
            })
            .child(match image {
                Some(image) => img(image).max_w_full().max_h_full().rounded(px(3.)).when(rejected, |i| i.opacity(0.35)).into_any_element(),
                None => div().size(px(edge * 0.5)).rounded(px(4.)).bg(theme::track()).into_any_element(),
            })
            .when_some(label_col, |d, col| {
                d.child(div().absolute().bottom(px(5.)).right(px(5.)).size(px(7.)).rounded_full().bg(col))
            })
    }

    fn filmstrip(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        const EDGE: f32 = STRIP - 16.0;
        const GAP: f32 = 2.0;
        const PAD: f32 = 8.0;
        let pitch = EDGE + GAP;
        let count = self.library.read(cx).photos.len();
        let width = f32::from(window.viewport_size().width) - self.left() - INSPECTOR - 2.0 * MARGIN;
        let scrolled = -f32::from(self.strip.offset().x);
        let first = (((scrolled - PAD) / pitch).floor().max(0.0) as usize).min(count);
        let last = (((scrolled + width) / pitch).ceil().max(0.0) as usize + 1).clamp(first, count);
        let ids: Vec<String> = self.library.read(cx).photos[first..last].iter().map(|r| r.file.id.clone()).collect();
        self.library.update(cx, |l, cx| l.want(&ids, cx));
        let current = self.develop.read(cx).photo_id.clone();
        let thumbs: Vec<_> = ids
            .iter()
            .map(|id| {
                let image = self.library.read(cx).picture(id).map(|p| p.image.clone());
                self.thumb(id, image, current.as_deref() == Some(id.as_str()), EDGE, cx).flex_none().into_any_element()
            })
            .collect();
        let before = (first > 0).then(|| div().flex_none().w(px(first as f32 * pitch - GAP)).into_any_element());
        let after = (last < count).then(|| div().flex_none().w(px((count - last) as f32 * pitch - GAP)).into_any_element());
        self.glass
            .pane("strip", 20.0)
            .occlude()
            .absolute()
            .left(px(self.left()))
            .right(px(INSPECTOR + 2.0 * MARGIN))
            .bottom(px(MARGIN))
            .h(px(STRIP))
            .child(
                div()
                    .id("strip-scroll")
                    .size_full()
                    .track_scroll(&self.strip)
                    .overflow_x_scroll()
                    .flex()
                    .items_center()
                    .gap(px(GAP))
                    .px(px(PAD))
                    .children(before)
                    .children(thumbs)
                    .children(after),
            )
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.library.read(cx).folder.is_some() {
            return self.browse_grid(RAIL + 2.0 * MARGIN, INSPECTOR + 2.0 * MARGIN, TOP + MARGIN, window, cx);
        }
        let me = cx.entity();
        div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .child(div().text_size(px(20.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::primary()).child("Open a folder of photos"))
            .child(div().text_size(px(13.)).text_color(theme::secondary()).child("Filmlab edits the photos in place and saves XMP sidecars next to them."))
            .child(
                div()
                    .id("open-first")
                    .mt(px(8.))
                    .px(px(16.))
                    .py(px(8.))
                    .rounded_full()
                    .bg(theme::accent())
                    .text_color(theme::backdrop())
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .on_click(move |_, window, cx| me.update(cx, |app, cx| app.prompt_folder(&OpenFolder, window, cx)))
                    .child("Choose folder…"),
            )
            .into_any_element()
    }

    pub fn set_tool(&mut self, tool: Tool, cx: &mut Context<Self>) {
        if self.mode != Mode::Develop {
            return;
        }
        let current = self.develop.read(cx).tool;
        let next = if current == tool && tool != Tool::Edit { Tool::Edit } else { tool };
        self.ui.profiles_open = false;
        if self.rail.is_saving() {
            rail::cancel_save(self, cx);
        }
        if current == Tool::Masks && next != Tool::Masks {
            self.tools.masks.reset_transient();
        }
        self.develop.update(cx, |d, cx| d.set_tool(next, cx));
        cx.notify();
    }

    fn tool_row(&self, active: Tool, cx: &mut Context<Self>) -> impl IntoElement {
        let me = cx.entity();
        let tools = [(Tool::Edit, "Edit", "sliders-horizontal"), (Tool::Crop, "Crop", "crop"), (Tool::Heal, "Heal", "bandage"), (Tool::Masks, "Masks", "paint-brush02")];
        div().p(px(10.)).pb(px(2.)).child(div().flex().p(px(2.)).gap(px(2.)).rounded(px(10.)).bg(theme::surface()).children(tools.into_iter().map(move |(tool, label, glyph)| {
            let me = me.clone();
            let on = tool == active;
            let clickable = !on || (tool == Tool::Edit && (self.ui.profiles_open || self.rail.is_saving()));
            div()
                .id(label)
                .flex_1()
                .h(px(30.))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .rounded(px(8.))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if on { theme::primary() } else { theme::label() })
                .when(on, |d| d.bg(theme::fill()))
                .when(clickable, |d| d.cursor_pointer())
                .when(!on, |d| d.hover(|s| s.bg(theme::hover())))
                .on_click(move |_, _, cx| me.update(cx, |app, cx| app.set_tool(tool, cx)))
                .child(icon::icon(glyph, px(14.)))
                .child(label)
        })))
    }

    fn open_compare_menu(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        use crate::menu::{Entry, popup_at};
        let d = self.develop.read(cx);
        let compare = d.compare;
        let source_label = d.compare_source.label();
        let snap_key = d.photo_id.as_deref().and_then(|id| self.library.read(cx).record(id).map(|r| r.file.canonical_key.clone()));
        let snaps: Vec<crate::snapshots::Snapshot> = snap_key.as_deref().map(|k| self.snapshots.read(cx).list(k).to_vec()).unwrap_or_default();
        let mut entries = vec![
            Entry::Tagged { label: "After".into(), checked: compare == Compare::After, tag: 1 },
            Entry::Tagged { label: "Before (\\)".into(), checked: compare == Compare::Before, tag: 2 },
            Entry::Tagged { label: "Split View (Y)".into(), checked: compare == Compare::Split, tag: 3 },
            Entry::Tagged { label: "Side by Side (⇧Y)".into(), checked: compare == Compare::SideBySide, tag: 4 },
            Entry::Separator,
            Entry::Header("Before source".into()),
            Entry::Tagged { label: "Original".into(), checked: matches!(d.compare_source, CompareSource::Original), tag: 10 },
        ];
        for (i, snap) in snaps.iter().enumerate() {
            entries.push(Entry::Tagged { label: snap.name.clone(), checked: source_label == snap.name && !matches!(d.compare_source, CompareSource::Original), tag: 100 + i });
        }
        let rx = popup_at(window, at, entries);
        cx.spawn(async move |this, cx| {
            let Ok(Some(tag)) = rx.await else { return };
            let _ = this.update(cx, |app, cx| match tag {
                1 => app.develop.update(cx, |d, cx| d.set_compare(Compare::After, cx)),
                2 => app.develop.update(cx, |d, cx| d.set_compare(Compare::Before, cx)),
                3 => app.develop.update(cx, |d, cx| d.set_compare(Compare::Split, cx)),
                4 => app.develop.update(cx, |d, cx| d.set_compare(Compare::SideBySide, cx)),
                10 => app.develop.update(cx, |d, cx| d.set_compare_source(CompareSource::Original, cx)),
                t if t >= 100 => {
                    if let Some(snap) = snaps.get(t - 100)
                        && let Ok(settings) = crate::settings::Settings::parse(&snap.settings)
                    {
                        let film = snap.film_settings();
                        app.develop.update(cx, |d, cx| {
                            d.set_compare_source(CompareSource::Snapshot { name: snap.name.clone(), settings: Box::new(settings), film: film.map(Box::new) }, cx);
                            if d.compare == Compare::After {
                                d.set_compare(Compare::Split, cx);
                            }
                        });
                    }
                }
                _ => {}
            });
        })
        .detach();
    }

    fn open_zoom_menu(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        use crate::menu::{Entry, popup_at};
        let d = self.develop.read(cx);
        let is_fit = !self.is_zoomed(cx);
        let pct = (d.camera.scale * 100.0).round() as i32;
        let entries = vec![
            Entry::Tagged { label: "Fit (⌘0)".into(), checked: is_fit, tag: 0 },
            Entry::Separator,
            Entry::Tagged { label: "25%".into(), checked: !is_fit && (pct - 25).abs() <= 2, tag: 25 },
            Entry::Tagged { label: "50%".into(), checked: !is_fit && (pct - 50).abs() <= 2, tag: 50 },
            Entry::Tagged { label: "100% (⌘1)".into(), checked: !is_fit && (pct - 100).abs() <= 2, tag: 100 },
            Entry::Tagged { label: "200% (⌘2)".into(), checked: !is_fit && (pct - 200).abs() <= 2, tag: 200 },
            Entry::Tagged { label: "400%".into(), checked: !is_fit && (pct - 400).abs() <= 2, tag: 400 },
        ];
        let rx = popup_at(window, at, entries);
        cx.spawn(async move |this, cx| {
            let Ok(Some(tag)) = rx.await else { return };
            let _ = this.update(cx, |app, cx| match tag {
                0 => app.develop.update(cx, |d, cx| d.set_zoom(Zoom::Fit, true, false, cx)),
                p if p > 0 => app.set_zoom_scale(p as f64 / 100.0, cx),
                _ => {}
            });
        })
        .detach();
    }

    fn open_stage_menu(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        use crate::menu::{Entry, popup_at};
        let d = self.develop.read(cx);
        let clip_on = d.clipping_flags() != 0;
        let entries = vec![
            Entry::Tagged { label: "Auto Tone (⌘U)".into(), checked: false, tag: 1 },
            Entry::Tagged { label: "White Balance Selector (W)".into(), checked: d.dropper == Some(Dropper::WhiteBalance), tag: 2 },
            Entry::Tagged { label: "Reset All Adjustments (⇧⌘R)".into(), checked: false, tag: 3 },
            Entry::Separator,
            Entry::Tagged { label: "Before / After (\\)".into(), checked: d.compare == Compare::Before, tag: 10 },
            Entry::Tagged { label: "Split View (Y)".into(), checked: d.compare == Compare::Split, tag: 11 },
            Entry::Tagged { label: "Side by Side (⇧Y)".into(), checked: d.compare == Compare::SideBySide, tag: 12 },
            Entry::Tagged { label: "Show Clipping (J)".into(), checked: clip_on, tag: 13 },
            Entry::Separator,
            Entry::Tagged { label: "Rotate Left (⌘[)".into(), checked: false, tag: 20 },
            Entry::Tagged { label: "Rotate Right (⌘])".into(), checked: false, tag: 21 },
            Entry::Separator,
            Entry::Tagged { label: "Show in Finder (⌥⌘R)".into(), checked: false, tag: 30 },
        ];
        let rx = popup_at(window, at, entries);
        cx.spawn(async move |this, cx| {
            let Ok(Some(tag)) = rx.await else { return };
            let _ = this.update(cx, |app, cx| match tag {
                1 => app.run_auto_tone(cx),
                2 => app.develop.update(cx, |d, cx| d.toggle_dropper(Dropper::WhiteBalance, cx)),
                3 => {
                    app.develop.update(cx, |d, cx| d.reset_all(cx));
                    app.show_hud("Reset photo", None, cx);
                }
                10 => app.develop.update(cx, |d, cx| d.set_compare(if d.compare == Compare::Before { Compare::After } else { Compare::Before }, cx)),
                11 => app.develop.update(cx, |d, cx| d.set_compare(if d.compare == Compare::Split { Compare::After } else { Compare::Split }, cx)),
                12 => app.develop.update(cx, |d, cx| d.set_compare(if d.compare == Compare::SideBySide { Compare::After } else { Compare::SideBySide }, cx)),
                13 => app.develop.update(cx, |d, cx| d.toggle_clipping(cx)),
                20 => app.develop.update(cx, |d, cx| {
                    d.command("photo.rotateLeft", serde_json::json!({}), "Rotate left", "photo.rotateLeft", cx);
                }),
                21 => app.develop.update(cx, |d, cx| {
                    d.command("photo.rotateRight", serde_json::json!({}), "Rotate right", "photo.rotateRight", cx);
                }),
                30 => app.show_in_finder(cx),
                _ => {}
            });
        })
        .detach();
    }

    pub fn run_auto_tone(&mut self, cx: &mut Context<Self>) {
        if self.mode != Mode::Develop {
            return;
        }
        let me = cx.entity();
        self.develop.update(cx, |d, cx| {
            d.run_async_command(
                "develop.auto",
                serde_json::json!({}),
                "Auto tone",
                "develop.auto",
                move |res, cx| {
                    me.update(cx, |app, cx| match res {
                        Ok(_) => app.show_hud("Auto tone applied", None, cx),
                        Err(e) => app.show_hud(format!("Auto tone failed: {e}"), None, cx),
                    });
                },
                cx,
            );
        });
    }

    fn stage_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let d = self.develop.read(cx);
        let status = match d.status {
            Status::Failed => Some(d.error.clone().unwrap_or_else(|| "This photo couldn't be opened.".into())),
            Status::Loading | Status::Ready if d.photo_id.is_some() && d.fit.is_none() && self.restored.is_none() => Some("Loading…".to_string()),
            _ => None,
        };
        let dropper = d.dropper;
        let compare = d.compare;
        let split_pos = d.split_pos;
        let compare_label = d.compare_source.label();
        let zoom_label = if !self.is_zoomed(cx) {
            "Fit".to_string()
        } else {
            format!("{}%", (d.camera.scale * 100.0).round() as i32)
        };
        let stage = self.stage(window);
        let seen = Bounds::new(point(px(stage.x as f32), px(stage.y as f32)), size(px(stage.width as f32), px(stage.height as f32)));
        let fit = self.fit_frame(window, cx);
        let outline = fit.map(|(frame, _)| super::agent::outline(frame.intersect(&seen)));
        let split_overlay = (compare == Compare::Split).then_some(fit).flatten().map(|(frame, _)| {
            let x = f32::from(frame.origin.x) + f32::from(frame.size.width) * split_pos;
            let top = f32::from(frame.origin.y);
            let h = f32::from(frame.size.height);
            div()
                .absolute()
                .inset_0()
                .child(
                    div()
                        .absolute()
                        .left(px(x - 0.5))
                        .top(px(top))
                        .w(px(1.))
                        .h(px(h))
                        .bg(hsla(0., 0., 1., 0.72)),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(x - 13.))
                        .top(px(top + h * 0.5 - 13.))
                        .size(px(26.))
                        .rounded_full()
                        .bg(theme::sheet_bg())
                        .border_1()
                        .border_color(theme::outline())
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(10.))
                        .text_color(theme::primary())
                        .cursor_col_resize()
                        .child("◂▸"),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(f32::from(frame.origin.x) + 10.))
                        .top(px(top + 10.))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded_full()
                        .bg(theme::sheet_bg())
                        .text_size(px(11.))
                        .text_color(theme::secondary())
                        .child(compare_label.clone()),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(f32::from(frame.origin.x) + f32::from(frame.size.width) - 52.))
                        .top(px(top + 10.))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded_full()
                        .bg(theme::sheet_bg())
                        .text_size(px(11.))
                        .text_color(theme::secondary())
                        .child("After"),
                )
        });
        let sbs_overlay = (compare == Compare::SideBySide).then(|| {
            let half = (stage.width as f32 - 6.0) / 2.0;
            div()
                .absolute()
                .inset_0()
                .child(
                    div()
                        .absolute()
                        .left(px(stage.x as f32 + 12.))
                        .top(px(stage.y as f32 + 10.))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded_full()
                        .bg(theme::sheet_bg())
                        .text_size(px(11.))
                        .text_color(theme::secondary())
                        .child(compare_label),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(stage.x as f32 + half + 18.))
                        .top(px(stage.y as f32 + 10.))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded_full()
                        .bg(theme::sheet_bg())
                        .text_size(px(11.))
                        .text_color(theme::secondary())
                        .child("After"),
                )
        });
        let me = cx.entity();
        let zoom_pill = d.photo_id.is_some().then(|| {
            div()
                .id("zoom-pill")
                .absolute()
                .left(px(stage.x as f32 + 10.))
                .top(px((stage.y + stage.height) as f32 - 32.))
                .px(px(10.))
                .py(px(4.))
                .rounded_full()
                .bg(theme::sheet_bg())
                .border_1()
                .border_color(theme::outline())
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .font_features(theme::tabular())
                .text_color(theme::secondary())
                .cursor_pointer()
                .hover(|s| s.bg(theme::fill()).text_color(theme::primary()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |event, window, cx| {
                    me.update(cx, |app, cx| app.open_zoom_menu(event.position(), window, cx));
                })
                .child(format!("{zoom_label} ▾"))
        });
        div()
            .id("stage")
            .absolute()
            .inset_0()
            .when(dropper.is_some(), |d| d.cursor_crosshair())
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_down))
            .on_mouse_down(MouseButton::Right, cx.listener(|app, event: &MouseDownEvent, window, cx| {
                app.open_stage_menu(event.position, window, cx);
            }))
            .on_mouse_move(cx.listener(Self::on_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_up))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .on_pinch(cx.listener(Self::on_pinch))
            .children(self.restored_layer(window))
            .children(outline)
            .children(split_overlay)
            .children(sbs_overlay)
            .children(zoom_pill)
            .when_some(status, |d, text| {
                d.child(
                    div()
                        .absolute()
                        .left(px(stage.x as f32))
                        .top(px(stage.y as f32))
                        .w(px(stage.width as f32))
                        .h(px(stage.height as f32))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.))
                        .text_color(theme::secondary())
                        .child(text),
                )
            })
    }

    // why: zoomed in, a tool's overlay spans the whole photo, far past the stage; clipped to the stage it neither
    // draws nor takes clicks under the panels
    fn clipped_to_stage(&self, overlay: AnyElement, window: &Window) -> AnyElement {
        let stage = self.stage(window);
        let v = window.viewport_size();
        div()
            .absolute()
            .left(px(stage.x as f32))
            .top(px(stage.y as f32))
            .w(px(stage.width as f32))
            .h(px(stage.height as f32))
            .overflow_hidden()
            .child(div().absolute().left(px(-stage.x as f32)).top(px(-stage.y as f32)).w(v.width).h(v.height).child(overlay))
            .into_any_element()
    }

    fn painter(&self, window: &Window, cx: &App) -> impl IntoElement {
        let scene = self.push_frames(window, cx);
        let viewer = self.viewer.clone();
        canvas(
            |_, _, _| {},
            move |_, _, _, _| {
                if let (Some(scene), Some(viewer)) = (scene, viewer.borrow_mut().as_mut()) {
                    viewer.draw(scene);
                }
            },
        )
        .absolute()
        .size_0()
    }
}

impl Render for FilmlabApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _zone = crate::profile::zone!("ui render");
        self.renders += 1;
        self.readout_slot.vacate();
        self.glass.begin();
        self.library.update(cx, |l, _| l.begin_frame());
        if self.restored.is_some() && self.develop.read(cx).fit.is_some() {
            self.retire_restored();
        }
        for image in self.retired.drain(..) {
            cx.drop_image(image, Some(window));
        }
        let (stage, _) = self.device_stage(window);
        let viewport = Size { width: stage.width, height: stage.height };
        self.viewport_held = self.settle_viewport(window, viewport, cx);
        if self.mode == Mode::Develop {
            let held = self.viewport_held;
            let animating = self.develop.update(cx, |d, cx| {
                if !held {
                    d.set_viewport(viewport, cx);
                }
                d.tick()
            });
            if animating {
                window.request_animation_frame();
            }
        }
        let develop_mode = self.mode == Mode::Develop;
        let tool = self.develop.read(cx).tool;
        let curve_open = develop_mode
            && tool == Tool::Edit
            && !self.ui.profiles_open
            && !self.rail.is_saving()
            && self.ui.open.get("curve").copied().unwrap_or(false);
        self.develop.update(cx, |d, cx| d.watch_curve_input(curve_open, cx));
        let masks_open = develop_mode && tool == Tool::Masks;
        let masks_hold_focus = self.tools.masks.focus.as_ref().is_some_and(|focus| focus.is_focused(window));
        if window.focused(cx).is_none() || (!curve_open && self.ui.curve.holds_focus(window)) || (!masks_open && masks_hold_focus) {
            window.focus(&self.focus, cx);
        }
        let inspector_body = (develop_mode && !self.panels_hidden).then(|| {
            let body = if self.batch.is_choosing() {
                batch::chooser_panel(self, cx)
            } else if self.rail.is_saving() {
                rail::save_form(self, cx)
            } else {
                match tool {
                    Tool::Edit if self.ui.profiles_open => rail::profiles_panel(self, cx),
                    Tool::Edit => inspector(self, cx),
                    Tool::Crop => tools::crop::panel(self, window, cx),
                    Tool::Heal => tools::heal::panel(self, window, cx),
                    Tool::Masks => tools::masks::panel(self, window, cx),
                }
            };
            div().size_full().flex().flex_col().child(self.tool_row(tool, cx)).child(div().flex_1().min_h_0().child(body)).into_any_element()
        });
        self.shown_stage = Some(self.stage(window));
        let masks_on_viewer = self.masks_on_viewer(cx);
        tools::masks::show_on_viewer(&mut self.tools.masks, masks_on_viewer);
        let overlay = if develop_mode && tool != Tool::Edit {
            self.fit_frame(window, cx).and_then(|(frame, _)| match tool {
                Tool::Crop => tools::crop::overlay(self, frame, window, cx),
                Tool::Heal => tools::heal::overlay(self, frame, window, cx),
                Tool::Masks => tools::masks::overlay(self, frame, window, cx),
                Tool::Edit => None,
            })
        } else {
            None
        };
        self.sync_viewer_mask(cx, false);
        let overlay = overlay.map(|o| if self.is_zoomed(cx) { self.clipped_to_stage(o, window) } else { o });
        let rail_body = (develop_mode && self.rail_open && !self.panels_hidden).then(|| rail::rail(self, window, cx));
        let browse_panes = (!develop_mode && !self.panels_hidden && self.library.read(cx).folder.is_some()).then(|| (self.browse_rail(cx), self.browse_panel(cx)));
        let dialog = export::dialog(self, window, cx);
        let hud_bottom = if develop_mode && !self.panels_hidden { STRIP + 2.0 * MARGIN + 8.0 } else { MARGIN + 12.0 };
        let hud_capsule = super::hud::capsule(self, hud_bottom, cx);
        div()
            .size_full()
            .relative()
            .font_family(theme::FONT)
            .text_color(theme::primary())
            .track_focus(&self.focus)
            .key_context("Filmlab")
            .on_drop(cx.listener(|app, paths: &ExternalPaths, _, cx| {
                app.open_external_paths(paths.paths().to_vec(), cx);
            }))
            .on_action(cx.listener(Self::prompt_folder))
            .on_action(cx.listener(|app, _: &Undo, _, cx| {
                if app.mode == Mode::Browse {
                    batch::undo_batch(app, cx);
                } else {
                    app.develop.update(cx, |d, cx| d.undo(cx));
                }
            }))
            .on_action(cx.listener(|app, _: &Redo, _, cx| app.develop.update(cx, |d, cx| d.redo(cx))))
            .on_action(cx.listener(|app, _: &CopySettings, _, cx| batch::copy_settings(app, cx)))
            .on_action(cx.listener(|app, _: &CopySettingsChoose, _, cx| batch::open_chooser(app, ChooserMode::Copy, cx)))
            .on_action(cx.listener(|app, _: &PasteSettings, _, cx| batch::paste_settings(app, cx)))
            .on_action(cx.listener(|app, _: &PastePrevious, _, cx| batch::paste_previous(app, cx)))
            .on_action(cx.listener(|app, _: &SyncSettings, _, cx| {
                if app.targets().len() >= 2 {
                    batch::open_chooser(app, ChooserMode::Sync, cx);
                } else {
                    app.show_hud("Select 2 or more photos to Sync", None, cx);
                }
            }))
            .on_action(cx.listener(|app, _: &FocusSearch, window, cx| app.focus_search(window, cx)))
            .on_action(cx.listener(|app, _: &SurveyView, _, cx| app.toggle_survey(cx)))
            .on_action(cx.listener(|app, _: &TrashSelected, _, cx| {
                let ids = app.targets();
                batch::trash_photos(app, ids, cx);
            }))
            .on_action(cx.listener(|app, _: &ShowBrowse, _, cx| app.set_mode(Mode::Browse, cx)))
            .on_action(cx.listener(|app, _: &ShowDevelop, _, cx| {
                if let Some(id) = app.selected.clone() {
                    app.browse.survey = None;
                    app.open_photo(&id, cx);
                }
            }))
            .on_action(cx.listener(|app, _: &NextPhoto, _, cx| app.step_photo(1, cx)))
            .on_action(cx.listener(|app, _: &PreviousPhoto, _, cx| app.step_photo(-1, cx)))
            .on_action(cx.listener(Self::toggle_zoom))
            .on_action(cx.listener(|app, _: &ZoomIn, _, cx| {
                if app.mode == Mode::Browse {
                    app.step_grid_size(1, cx);
                } else {
                    app.step_zoom(1.5, cx);
                }
            }))
            .on_action(cx.listener(|app, _: &ZoomOut, _, cx| {
                if app.mode == Mode::Browse {
                    app.step_grid_size(-1, cx);
                } else {
                    app.step_zoom(1.0 / 1.5, cx);
                }
            }))
            .on_action(cx.listener(|app, _: &ZoomFit, _, cx| {
                if app.mode == Mode::Develop {
                    app.develop.update(cx, |d, cx| d.set_zoom(Zoom::Fit, true, false, cx));
                }
            }))
            .on_action(cx.listener(|app, _: &Zoom100, _, cx| app.set_zoom_scale(1.0, cx)))
            .on_action(cx.listener(|app, _: &Zoom200, _, cx| app.set_zoom_scale(2.0, cx)))
            .on_action(cx.listener(|app, _: &ToggleBefore, _, cx| {
                app.develop.update(cx, |d, cx| {
                    let next = if d.compare == Compare::Before { Compare::After } else { Compare::Before };
                    d.set_compare(next, cx)
                })
            }))
            .on_action(cx.listener(|app, _: &ToggleSplit, _, cx| {
                if app.mode == Mode::Develop {
                    app.develop.update(cx, |d, cx| {
                        let next = if d.compare == Compare::Split { Compare::After } else { Compare::Split };
                        d.set_compare(next, cx);
                    });
                }
            }))
            .on_action(cx.listener(|app, _: &ToggleSideBySide, _, cx| {
                if app.mode == Mode::Develop {
                    app.develop.update(cx, |d, cx| {
                        let next = if d.compare == Compare::SideBySide { Compare::After } else { Compare::SideBySide };
                        d.set_compare(next, cx);
                    });
                }
            }))
            .on_action(cx.listener(|app, _: &ToggleClipping, _, cx| {
                if app.mode == Mode::Develop {
                    app.develop.update(cx, |d, cx| d.toggle_clipping(cx));
                }
            }))
            .on_action(cx.listener(|app, _: &AutoTone, _, cx| app.run_auto_tone(cx)))
            .on_action(cx.listener(|app, _: &WhiteBalanceDropper, _, cx| {
                if app.mode == Mode::Develop {
                    if app.develop.read(cx).tool != Tool::Edit {
                        app.set_tool(Tool::Edit, cx);
                    }
                    app.develop.update(cx, |d, cx| d.toggle_dropper(Dropper::WhiteBalance, cx));
                }
            }))
            .on_action(cx.listener(|app, _: &NewSnapshot, window, cx| {
                if app.mode == Mode::Develop {
                    app.rail_open = true;
                    rail::start_new_snapshot(app, window, cx);
                }
            }))
            .on_action(cx.listener(|app, _: &TogglePanels, _, cx| {
                app.panels_hidden = !app.panels_hidden;
                cx.notify();
            }))
            .on_action(cx.listener(|app, _: &ResetPhoto, _, cx| {
                if app.mode == Mode::Develop {
                    app.develop.update(cx, |d, cx| d.reset_all(cx));
                    app.show_hud("Reset photo", None, cx);
                }
            }))
            .on_action(cx.listener(|app, _: &RotateLeft, _, cx| {
                if app.mode == Mode::Develop {
                    app.develop.update(cx, |d, cx| {
                        d.command("photo.rotateLeft", serde_json::json!({}), "Rotate left", "photo.rotateLeft", cx);
                    });
                }
            }))
            .on_action(cx.listener(|app, _: &RotateRight, _, cx| {
                if app.mode == Mode::Develop {
                    app.develop.update(cx, |d, cx| {
                        d.command("photo.rotateRight", serde_json::json!({}), "Rotate right", "photo.rotateRight", cx);
                    });
                }
            }))
            .on_action(cx.listener(|app, _: &ShowInFinder, _, cx| app.show_in_finder(cx)))
            .on_action(cx.listener(|app, _: &Rate0, _, cx| app.set_rating(0, cx)))
            .on_action(cx.listener(|app, _: &Rate1, _, cx| app.set_rating(1, cx)))
            .on_action(cx.listener(|app, _: &Rate2, _, cx| app.set_rating(2, cx)))
            .on_action(cx.listener(|app, _: &Rate3, _, cx| app.set_rating(3, cx)))
            .on_action(cx.listener(|app, _: &Rate4, _, cx| app.set_rating(4, cx)))
            .on_action(cx.listener(|app, _: &Rate5, _, cx| app.set_rating(5, cx)))
            .on_action(cx.listener(|app, _: &LabelRed, _, cx| app.toggle_label("red", cx)))
            .on_action(cx.listener(|app, _: &LabelYellow, _, cx| app.toggle_label("yellow", cx)))
            .on_action(cx.listener(|app, _: &LabelGreen, _, cx| app.toggle_label("green", cx)))
            .on_action(cx.listener(|app, _: &LabelBlue, _, cx| app.toggle_label("blue", cx)))
            .on_key_down(cx.listener(|app, event: &KeyDownEvent, _, cx| {
                if app.mode == Mode::Browse && app.browse.survey.is_some() && event.keystroke.key == "backspace" && !event.keystroke.modifiers.platform {
                    app.drop_from_survey(cx);
                    cx.stop_propagation();
                    return;
                }
                if app.develop.read(cx).tool == Tool::Masks && tools::masks::on_key(app, event, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|app, _: &Export, window, cx| export::open(app, window, cx)))
            .on_action(cx.listener(|app, _: &ExportPrevious, window, cx| export::export_previous(app, window, cx)))
            .on_action(cx.listener(|_, _: &OpenSettings, window, cx| {
                let me = cx.entity();
                super::settings::open(&me, window.window_handle(), cx);
            }))
            .on_action(cx.listener(|app, _: &EditTool, _, cx| app.set_tool(Tool::Edit, cx)))
            .on_action(cx.listener(|app, _: &CropTool, _, cx| app.set_tool(Tool::Crop, cx)))
            .on_action(cx.listener(|app, _: &HealTool, _, cx| app.set_tool(Tool::Heal, cx)))
            .on_action(cx.listener(|app, _: &MasksTool, _, cx| app.set_tool(Tool::Masks, cx)))
            .on_action(cx.listener(|app, _: &ToggleRail, _, cx| {
                app.rail_open = !app.rail_open;
                let open = app.rail_open;
                preferences::update_session(|s| s.rail_open = Some(open));
                cx.notify();
            }))
            .when(develop_mode, |d| d.child(self.stage_layer(window, cx)))
            .children(overlay)
            .when(!develop_mode, |d| d.child(self.browse(window, cx)).child(self.browse_input_watch(cx)))
            .when_some(browse_panes, |d, (rail_body, panel_body)| {
                d.child(self.glass.pane("browse-rail", 22.0).occlude().absolute().left(px(MARGIN)).top(px(TOP + MARGIN)).bottom(px(MARGIN)).w(px(RAIL)).child(rail_body))
                    .child(self.glass.pane("browse-panel", 22.0).occlude().absolute().right(px(MARGIN)).top(px(TOP + MARGIN)).bottom(px(MARGIN)).w(px(INSPECTOR)).child(panel_body))
            })
            .on_action(cx.listener(|app, _: &FlagPick, _, cx| app.flag("pick", cx)))
            .on_action(cx.listener(|app, _: &FlagReject, _, cx| app.flag("reject", cx)))
            .on_action(cx.listener(|app, _: &Unflag, _, cx| app.flag("none", cx)))
            .on_action(cx.listener(|app, _: &SelectAll, _, cx| app.select_all(cx)))
            .on_action(cx.listener(|app, _: &ClearSelection, _, cx| {
                if app.batch.is_choosing() {
                    batch::cancel_chooser(app, cx);
                } else if app.mode == Mode::Browse {
                    app.clear_selection(cx);
                } else if app.develop.read(cx).dropper.is_some() {
                    app.develop.update(cx, |d, cx| {
                        d.dropper = None;
                        cx.notify();
                    });
                } else if app.rail.is_editing_snapshot() {
                    rail::cancel_snapshot_edit(app, cx);
                } else if app.rail.is_saving() {
                    rail::cancel_save(app, cx);
                } else if app.ui.profiles_open {
                    app.ui.profiles_open = false;
                    cx.notify();
                } else if app.develop.read(cx).tool != Tool::Edit {
                    app.set_tool(Tool::Edit, cx);
                } else if app.develop.read(cx).compare != Compare::After {
                    app.develop.update(cx, |d, cx| d.set_compare(Compare::After, cx));
                }
            }))
            .on_action(cx.listener(|app, _: &OpenFocused, _, cx| {
                if app.mode == Mode::Browse
                    && let Some(id) = app.selected.clone()
                {
                    app.open_photo(&id, cx);
                }
            }))
            .on_action(cx.listener(|app, _: &MoveUp, _, cx| app.step_focus(0, -1, false, cx)))
            .on_action(cx.listener(|app, _: &MoveDown, _, cx| app.step_focus(0, 1, false, cx)))
            .on_action(cx.listener(|app, _: &ExtendLeft, _, cx| app.step_focus(-1, 0, true, cx)))
            .on_action(cx.listener(|app, _: &ExtendRight, _, cx| app.step_focus(1, 0, true, cx)))
            .on_action(cx.listener(|app, _: &ExtendUp, _, cx| app.step_focus(0, -1, true, cx)))
            .on_action(cx.listener(|app, _: &ExtendDown, _, cx| app.step_focus(0, 1, true, cx)))
            .child(self.top_bar(cx))
            .when_some(inspector_body, |d, body| {
                d.child(self.glass.pane("inspector", 22.0).occlude().absolute().right(px(MARGIN)).top(px(TOP + MARGIN)).bottom(px(MARGIN)).w(px(INSPECTOR)).child(body))
            })
            .when_some(rail_body, |d, body| {
                d.child(self.glass.pane("rail", 22.0).occlude().absolute().left(px(MARGIN)).top(px(TOP + MARGIN)).bottom(px(MARGIN)).w(px(RAIL)).child(body))
            })
            .when(develop_mode && !self.panels_hidden, |d| d.child(self.filmstrip(window, cx)))
            .children(hud_capsule)
            .children(dialog)
            .child(self.painter(window, cx))
            .child(self.glass.finish())
    }
}

pub fn bind(cx: &mut App) {
    // why: single keys stay out of text fields, which handle their own typing
    let keys = Some("Filmlab && !Input && !Dialog");
    let cmd = Some("Filmlab && !Dialog");
    cx.bind_keys([
        KeyBinding::new("cmd-o", OpenFolder, cmd),
        KeyBinding::new("cmd-,", OpenSettings, cmd),
        KeyBinding::new("cmd-z", Undo, keys),
        KeyBinding::new("cmd-shift-z", Redo, keys),
        KeyBinding::new("cmd-c", CopySettings, keys),
        KeyBinding::new("cmd-shift-c", CopySettingsChoose, keys),
        KeyBinding::new("cmd-v", PasteSettings, keys),
        KeyBinding::new("cmd-alt-v", PastePrevious, keys),
        KeyBinding::new("cmd-shift-s", SyncSettings, keys),
        KeyBinding::new("cmd-f", FocusSearch, cmd),
        KeyBinding::new("cmd-u", AutoTone, keys),
        KeyBinding::new("cmd-shift-r", ResetPhoto, keys),
        KeyBinding::new("cmd-[", RotateLeft, keys),
        KeyBinding::new("cmd-]", RotateRight, keys),
        KeyBinding::new("cmd-=", ZoomIn, keys),
        KeyBinding::new("cmd--", ZoomOut, keys),
        KeyBinding::new("cmd-0", ZoomFit, keys),
        KeyBinding::new("cmd-1", Zoom100, keys),
        KeyBinding::new("cmd-2", Zoom200, keys),
        KeyBinding::new("cmd-shift-n", NewSnapshot, keys),
        KeyBinding::new("cmd-backspace", TrashSelected, keys),
        KeyBinding::new("cmd-alt-r", ShowInFinder, cmd),
        KeyBinding::new("cmd-shift-e", Export, cmd),
        KeyBinding::new("cmd-alt-shift-e", ExportPrevious, cmd),
        KeyBinding::new("cmd-\\", ToggleRail, cmd),
        KeyBinding::new("g", ShowBrowse, keys),
        KeyBinding::new("d", ShowDevelop, keys),
        KeyBinding::new("n", SurveyView, keys),
        KeyBinding::new("right", NextPhoto, keys),
        KeyBinding::new("left", PreviousPhoto, keys),
        KeyBinding::new("up", MoveUp, keys),
        KeyBinding::new("down", MoveDown, keys),
        KeyBinding::new("shift-left", ExtendLeft, keys),
        KeyBinding::new("shift-right", ExtendRight, keys),
        KeyBinding::new("shift-up", ExtendUp, keys),
        KeyBinding::new("shift-down", ExtendDown, keys),
        KeyBinding::new("z", ToggleZoom, keys),
        KeyBinding::new("space", ToggleZoom, keys),
        KeyBinding::new("\\", ToggleBefore, keys),
        KeyBinding::new("y", ToggleSplit, keys),
        KeyBinding::new("shift-y", ToggleSideBySide, keys),
        KeyBinding::new("j", ToggleClipping, keys),
        KeyBinding::new("tab", TogglePanels, keys),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("e", EditTool, keys),
        KeyBinding::new("r", CropTool, keys),
        KeyBinding::new("q", HealTool, keys),
        KeyBinding::new("m", MasksTool, keys),
        KeyBinding::new("w", WhiteBalanceDropper, keys),
        KeyBinding::new("p", FlagPick, keys),
        KeyBinding::new("x", FlagReject, keys),
        KeyBinding::new("u", Unflag, keys),
        KeyBinding::new("0", Rate0, keys),
        KeyBinding::new("1", Rate1, keys),
        KeyBinding::new("2", Rate2, keys),
        KeyBinding::new("3", Rate3, keys),
        KeyBinding::new("4", Rate4, keys),
        KeyBinding::new("5", Rate5, keys),
        KeyBinding::new("6", LabelRed, keys),
        KeyBinding::new("7", LabelYellow, keys),
        KeyBinding::new("8", LabelGreen, keys),
        KeyBinding::new("9", LabelBlue, keys),
        KeyBinding::new("cmd-a", SelectAll, keys),
        KeyBinding::new("escape", ClearSelection, keys),
        KeyBinding::new("enter", OpenFocused, keys),
    ]);
    super::curve::bind(cx);
    cx.on_action(|_: &Quit, cx| super::quit::quit(cx));
    cx.set_menus([
        Menu {
            name: "Filmlab".into(),
            items: vec![
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::action("Quit Filmlab", Quit),
            ],
            disabled: false,
        },
        Menu {
            name: "File".into(),
            items: vec![
                MenuItem::action("Open Folder…", OpenFolder),
                MenuItem::separator(),
                MenuItem::action("Export…", Export),
                MenuItem::action("Export with Previous", ExportPrevious),
                MenuItem::separator(),
                MenuItem::action("Show in Finder", ShowInFinder),
            ],
            disabled: false,
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::action("Undo", Undo),
                MenuItem::action("Redo", Redo),
                MenuItem::separator(),
                MenuItem::action("Copy Settings", CopySettings),
                MenuItem::action("Copy Settings…", CopySettingsChoose),
                MenuItem::action("Paste Settings", PasteSettings),
                MenuItem::action("Paste from Previous", PastePrevious),
                MenuItem::action("Sync Settings…", SyncSettings),
                MenuItem::separator(),
                MenuItem::action("Select All", SelectAll),
                MenuItem::action("Find", FocusSearch),
            ],
            disabled: false,
        },
        Menu {
            name: "Photo".into(),
            items: vec![
                MenuItem::action("Flag as Pick", FlagPick),
                MenuItem::action("Flag as Reject", FlagReject),
                MenuItem::action("Unflag", Unflag),
                MenuItem::separator(),
                MenuItem::action("Rotate Left", RotateLeft),
                MenuItem::action("Rotate Right", RotateRight),
                MenuItem::separator(),
                MenuItem::action("Auto Tone", AutoTone),
                MenuItem::action("Reset All Adjustments", ResetPhoto),
                MenuItem::action("New Snapshot…", NewSnapshot),
                MenuItem::separator(),
                MenuItem::action("Move to Trash", TrashSelected),
            ],
            disabled: false,
        },
        Menu {
            name: "Tools".into(),
            items: vec![
                MenuItem::action("Edit", EditTool),
                MenuItem::action("Crop & Transform", CropTool),
                MenuItem::action("Heal & Red Eye", HealTool),
                MenuItem::action("Masks", MasksTool),
                MenuItem::separator(),
                MenuItem::action("White Balance Selector", WhiteBalanceDropper),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Library", ShowBrowse),
                MenuItem::action("Develop", ShowDevelop),
                MenuItem::action("Survey / Compare", SurveyView),
                MenuItem::separator(),
                MenuItem::action("History & Snapshots", ToggleRail),
                MenuItem::action("Hide Panels", TogglePanels),
                MenuItem::separator(),
                MenuItem::action("Zoom In", ZoomIn),
                MenuItem::action("Zoom Out", ZoomOut),
                MenuItem::action("Zoom to Fit", ZoomFit),
                MenuItem::action("100%", Zoom100),
                MenuItem::action("200%", Zoom200),
                MenuItem::separator(),
                MenuItem::action("Before / After", ToggleBefore),
                MenuItem::action("Split View", ToggleSplit),
                MenuItem::action("Side by Side", ToggleSideBySide),
                MenuItem::action("Show Clipping", ToggleClipping),
                MenuItem::separator(),
                MenuItem::action("Next Photo", NextPhoto),
                MenuItem::action("Previous Photo", PreviousPhoto),
            ],
            disabled: false,
        },
    ]);
}
