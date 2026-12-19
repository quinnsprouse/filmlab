pub mod run;
mod view;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt;
use gpui_kit::{AppContext, Context, FocusHandle, Window};

use crate::ui::app::{FilmlabApp, Mode};
use run::{Choices, Job};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Running,
    Done,
}

pub struct State {
    open: bool,
    more_open: bool,
    phase: Phase,
    choices: Choices,
    focus: Option<FocusHandle>,
    previous: Option<FocusHandle>,
    token: u64,
    cancel: Arc<AtomicBool>,
    workers: usize,
    total: usize,
    finished: usize,
    exported: Vec<PathBuf>,
    errors: Vec<String>,
}

impl Default for State {
    fn default() -> Self {
        State {
            open: false,
            more_open: false,
            phase: Phase::Idle,
            choices: Choices::default(),
            focus: None,
            previous: None,
            token: 0,
            cancel: Arc::default(),
            workers: 0,
            total: 0,
            finished: 0,
            exported: Vec::new(),
            errors: Vec::new(),
        }
    }
}

impl State {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The exported files and the errors, once a run has finished.
    pub fn outcome(&self) -> Option<(&[PathBuf], &[String])> {
        (self.phase == Phase::Done).then_some((self.exported.as_slice(), self.errors.as_slice()))
    }

    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn record(&mut self, name: &str, result: Result<PathBuf, String>) {
        self.finished += 1;
        match result {
            Ok(path) => self.exported.push(path),
            Err(e) => self.errors.push(format!("{name}: {e}")),
        }
    }
}

pub fn dialog(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) -> Option<gpui_kit::AnyElement> {
    view::dialog(app, window, cx)
}

pub fn open(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) {
    if app.export.open {
        return;
    }
    let focus = cx.focus_handle();
    let state = &mut app.export;
    state.previous = window.focused(cx);
    state.open = true;
    state.phase = Phase::Idle;
    state.exported.clear();
    state.errors.clear();
    window.focus(&focus, cx);
    state.focus = Some(focus);
    cx.notify();
}

pub fn export_previous(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) {
    if app.export.open {
        return;
    }
    if ids(app, cx).is_empty() {
        app.show_hud("No photos to export", None, cx);
        return;
    }
    open(app, window, cx);
    start(app, cx);
}

fn choose_destination(cx: &mut Context<FilmlabApp>) {
    let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Export Folder".into()),
    });
    cx.spawn(async move |this, cx| {
        if let Ok(Ok(Some(paths))) = rx.await
            && let Some(dir) = paths.into_iter().next()
        {
            crate::preferences::remember_export_destination(&dir);
            let _ = this.update(cx, |app, cx| {
                app.export.choices.destination = run::Destination::Custom(dir);
                cx.notify();
            });
        }
    })
    .detach();
}

// why: Develop exports the open photo and Browse the selection, or every photo when none is selected
fn ids(app: &FilmlabApp, cx: &gpui_kit::App) -> Vec<String> {
    if app.mode == Mode::Develop {
        let open = app.develop.read(cx).photo_id.clone();
        return open.or_else(|| app.selected.clone()).into_iter().collect();
    }
    match app.targets() {
        targets if targets.is_empty() => app.library.read(cx).photos.iter().map(|r| r.file.id.clone()).collect(),
        targets => targets,
    }
}

fn close(app: &mut FilmlabApp, window: &mut Window, cx: &mut Context<FilmlabApp>) {
    let state = &mut app.export;
    state.cancel.store(true, Ordering::Relaxed);
    state.token += 1;
    state.open = false;
    state.phase = Phase::Idle;
    state.focus = None;
    if let Some(previous) = state.previous.take() {
        window.focus(&previous, cx);
    }
    cx.notify();
}

fn back(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    app.export.phase = Phase::Idle;
    app.export.errors.clear();
    app.export.exported.clear();
    cx.notify();
}

fn start(app: &mut FilmlabApp, cx: &mut Context<FilmlabApp>) {
    if app.export.phase != Phase::Idle {
        return;
    }
    let ids = ids(app, cx);
    if ids.is_empty() {
        return;
    }
    app.develop.update(cx, |d, cx| d.flush(cx));
    let planned = run::jobs_for(app.library.read(cx), app.develop.read(cx), &ids, &app.export.choices);
    let state = &mut app.export;
    state.token += 1;
    state.cancel = Arc::default();
    state.phase = Phase::Running;
    state.total = ids.len();
    state.finished = 0;
    state.exported.clear();
    state.errors.clear();
    let mut jobs = Vec::with_capacity(planned.len());
    for (id, job) in planned {
        match job {
            Ok(job) => jobs.push((id, Ok(job))),
            Err(e) => state.record(&id, Err(e)),
        }
    }
    state.workers = usize::from(!jobs.is_empty());
    if state.workers == 0 {
        state.phase = Phase::Done;
        cx.notify();
        return;
    }
    let ignores = app.library.read(cx).export_ignore_handle();
    let run = Worker { token: app.export.token, cancel: app.export.cancel.clone(), choices: app.export.choices.clone(), ignores };
    spawn_pipeline(jobs, run, cx);
    cx.notify();
}

#[derive(Clone)]
struct Worker {
    token: u64,
    cancel: Arc<AtomicBool>,
    choices: Choices,
    ignores: run::IgnoreHandle,
}

fn spawn_pipeline(jobs: Vec<(String, Result<Job, String>)>, run: Worker, cx: &mut Context<FilmlabApp>) {
    let Worker { token, cancel, choices, ignores } = run;
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<(String, Result<PathBuf, String>)>();
    let batch_cancel = cancel.clone();
    cx.background_spawn(async move {
        run::run_batch(jobs, choices, None, Some(ignores), batch_cancel, move |_id, name, result| {
            let _ = tx.unbounded_send((name, result));
        });
    })
    .detach();
    cx.spawn(async move |this, cx| {
        while let Some((name, result)) = rx.next().await {
            let alive = this.update(cx, |app, cx| {
                if app.export.token != token {
                    return false;
                }
                app.export.record(&name, result);
                cx.notify();
                true
            });
            if !alive.unwrap_or(false) {
                cancel.store(true, Ordering::Relaxed);
                break;
            }
        }
        let _ = this.update(cx, |app, cx| {
            if app.export.token == token {
                app.export.workers = 0;
                app.export.phase = Phase::Done;
                cx.notify();
            }
        });
    })
    .detach();
}
