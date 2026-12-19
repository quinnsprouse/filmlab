use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use filmlab_engine::core::{self, Commands, DevelopSettings, Engine, Facts};
use gpui_kit::{AppContext, AsyncApp};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex as Queue, OwnedMutexGuard, Semaphore, SemaphorePermit};

use crate::develop::plans::{Level, PREVIEW_EDGE};
use crate::develop::{Applied, RenderJob, Step, source_key};
use crate::film::{FilmSettings, render_film};
use crate::library::{PhotoRecord, PhotoState};
use crate::mcp::tools::Output;
use crate::mcp::tools::look::Shot;
use crate::settings::Settings;
use crate::ui::driver::Driver;

/// How many photos agents may hold open off screen at once, how many of those keep their decodes, and how long an
/// idle one (or its decodes) lives. A session without its decodes costs little and keeps the photo's history.
const SESSIONS: usize = 16;
const LIVE: usize = 2;
const IDLE: Duration = Duration::from_secs(600);
const FULL_IDLE: Duration = Duration::from_secs(5);
const PREVIEW_IDLE: Duration = Duration::from_secs(10);
const SWEEP: Duration = Duration::from_secs(5);
const SHOT_IDLE: Duration = Duration::from_secs(60);
const COALESCE: Duration = Duration::from_millis(900);
const KEPT: usize = 24;
const KEPT_BYTES: usize = 96 << 20;
/// How many photos calls on several photos work on at once, across every caller; a busy photo keeps its decodes
/// past `LIVE` until its call ends.
const AT_ONCE: usize = 4;
/// How long agents leave the hub without a call before the AI models it may have loaded are let go.
const MODELS_IDLE: Duration = Duration::from_secs(60);
/// How many mask trials the hub keeps for a later look or commit, and how long each lives.
const TRIALS: usize = 16;
const TRIAL_IDLE: Duration = Duration::from_secs(600);
/// The id a step of an atomic run gives to name the mask the step before it left active.
pub const ACTIVE_MASK: &str = "$activeMask";
const GONE: &str = "Filmlab's window is gone";
pub const NO_PHOTO: &str = "no photo is open; photos open first, or pass photo";

fn unknown_trial(handle: &str) -> String {
    format!("no trial {handle}: trials live {} minutes and are made once; run look compare with the patch again", TRIAL_IDLE.as_secs() / 60)
}

pub(super) fn long_edge(facts: &Value) -> f64 {
    facts["width"].as_f64().unwrap_or(0.0).max(facts["height"].as_f64().unwrap_or(0.0))
}

/// Runs LightCraft `steps` in order on `commands`, an id of [`ACTIVE_MASK`] standing for the mask the step before
/// left active: their results, and the photo's settings after the last. The first that fails stops the run.
fn run_steps(commands: &mut Commands, steps: &[(&str, Value)]) -> Result<(Vec<Value>, Option<Arc<DevelopSettings>>), String> {
    let mut results = Vec::with_capacity(steps.len());
    let mut last = None;
    let mut active: Option<u64> = None;
    for (command, params) in steps {
        let mut params = params.clone();
        if let (Some(id), Some(fields)) = (active, params.as_object_mut())
            && fields.get("id").and_then(Value::as_str) == Some(ACTIVE_MASK)
        {
            fields.insert("id".into(), json!(id));
        }
        let (result, settings) = commands.run_settings(command, &params).map_err(|e| format!("{command}: {e}"))?;
        if let Some(id) = result.get("activeMask").and_then(Value::as_u64) {
            active = Some(id);
        }
        results.push(result);
        last = Some(settings);
    }
    Ok((results, last))
}

/// The settings `steps` would leave the edit `settings` of a photo with `facts` in, worked out in a LightCraft
/// session of their own, so nothing the photo has (its history, sidecar or the window) changes.
pub fn run_detached(facts: &Value, settings: &Value, steps: &[(&str, Value)]) -> Result<(Vec<Value>, Value), String> {
    let parsed = Facts::deserialize(facts).map_err(|e| e.to_string())?;
    let mut commands = Commands::new();
    commands.open_settings(&parsed, (*Settings::parse(settings)?).clone())?;
    let (results, last) = run_steps(&mut commands, steps)?;
    Ok((results, last.map_or_else(|| settings.clone(), |s| Settings::from(s).to_value())))
}

/// A photo an agent edits without opening it in the window: its own engine and LightCraft session, its own history,
/// and every change saved through the library like Develop's.
pub struct Session {
    pub id: String,
    folder: PathBuf,
    path: PathBuf,
    pub facts: Value,
    parsed_facts: Facts,
    pub before: Settings,
    pub settings: Settings,
    pub film: Option<FilmSettings>,
    pub history: Vec<Step>,
    pub cursor: usize,
    pub applied: Option<Applied>,
    commands: Commands,
    engine: Arc<Mutex<Engine>>,
    preview: bool,
    full: bool,
    invalidated: bool,
    used: Instant,
    full_used: Instant,
}

impl Session {
    fn open(record: &PhotoRecord, folder: PathBuf) -> Result<Session, String> {
        let (Some(probed), Some(state)) = (&record.probed, &record.state) else {
            return Err(format!("{} is still being indexed; try again in a moment", record.file.id));
        };
        let parsed_facts = Facts::deserialize(&probed.facts).map_err(|e| e.to_string())?;
        let mut commands = Commands::new();
        commands.open_settings(&parsed_facts, (*state.settings).clone())?;
        commands.attach(record.file.path.clone());
        let film = state.film();
        let now = Instant::now();
        Ok(Session {
            id: record.file.id.clone(),
            folder,
            path: record.file.path.clone(),
            facts: probed.facts.clone(),
            parsed_facts,
            before: probed.defaults.clone(),
            settings: state.settings.clone(),
            film: film.clone(),
            history: vec![Step { label: "Opened".into(), key: "open".into(), settings: state.settings.clone(), film, at: now }],
            cursor: 0,
            applied: None,
            commands,
            engine: Arc::new(Mutex::new(Engine::new())),
            preview: false,
            full: false,
            invalidated: false,
            used: now,
            full_used: now,
        })
    }

    fn reopen(&mut self) -> Result<(), String> {
        let settings = self.settings.clone();
        self.open_commands(&settings)
    }

    fn open_commands(&mut self, settings: &Settings) -> Result<(), String> {
        self.commands.open_settings(&self.parsed_facts, (**settings).clone())
    }

    // why: the same history rules as Develop's commit; agent keys are unique, so only a profile re-applied within
    // the coalescing window replaces its own step
    fn commit(&mut self, settings: Settings, label: &str, key: &str, film: Option<FilmSettings>) {
        if key.starts_with("profile") {
            let _ = self.open_commands(&settings);
        }
        self.history.truncate(self.cursor + 1);
        let now = Instant::now();
        if self.history.last().is_some_and(|last| last.key == key && now.duration_since(last.at) < COALESCE) {
            self.history.pop();
        }
        self.history.push(Step { label: label.to_string(), key: key.to_string(), settings: settings.clone(), film: film.clone(), at: now });
        self.cursor = self.history.len() - 1;
        self.settings = settings;
        self.film = film;
    }

    fn try_command(&mut self, command: &str, params: &Value, label: &str, key: &str) -> Result<(Value, bool), String> {
        let (result, settings) = self.commands.run_settings(command, params)?;
        let settings = Settings::from(settings);
        let changed = settings != self.settings;
        if changed {
            let film = self.film.clone();
            self.commit(settings, label, key, film);
        }
        Ok((result, changed))
    }

    /// Runs `steps` as one history step, or changes nothing when one fails; returns their results and whether the
    /// photo changed.
    fn run_atomic(&mut self, steps: &[(&str, Value)], label: &str, key: &str) -> Result<(Vec<Value>, bool), String> {
        let (results, last) = match run_steps(&mut self.commands, steps) {
            Ok(out) => out,
            Err(e) => {
                self.reopen()?;
                return Err(e);
            }
        };
        let next = last.map(Settings::from).filter(|s| *s != self.settings);
        let changed = next.is_some();
        if let Some(settings) = next {
            let film = self.film.clone();
            self.commit(settings, label, key, film);
        }
        Ok((results, changed))
    }

    fn go_to(&mut self, index: usize) -> Result<(), String> {
        let step = self.history.get(index).cloned().ok_or("no such step")?;
        self.settings = step.settings;
        self.film = step.film;
        self.cursor = index;
        self.reopen()
    }

    // why: port of Develop::apply_profile; re-applying the same profile at the same step starts from the settings it
    // first saw, so the amount replaces the earlier application
    fn apply_profile(&mut self, profile_id: &str, partial: &Value, amount: f64, label: &str, film: Option<Option<FilmSettings>>) -> Result<(), String> {
        let (before, before_film) = match &self.applied {
            Some(a) if a.profile_id == profile_id && a.step == self.cursor => (a.before.clone(), a.before_film.clone()),
            _ => (self.settings.clone(), self.film.clone()),
        };
        let next = Settings::from(core::apply_profile_to(&before, partial, amount));
        let applied = film.map_or_else(|| before_film.clone(), |film| crate::film::blend(before_film.as_ref(), film.as_ref(), amount));
        self.commit(next, label, &format!("profile:{profile_id}"), applied);
        self.applied = Some(Applied { profile_id: profile_id.to_string(), before, before_film, step: self.cursor, photo_id: Some(self.id.clone()) });
        Ok(())
    }

    fn small(&self) -> bool {
        long_edge(&self.facts) <= PREVIEW_EDGE
    }

    fn decoded(&self) -> bool {
        self.preview || self.full
    }

    /// Frees the session's decodes at `levels` (the full one always goes); the next call decodes again.
    fn let_go(&mut self, levels: &[Level]) {
        self.full = false;
        self.preview &= !levels.contains(&Level::Preview);
        if let Ok(mut engine) = self.engine.lock() {
            for level in levels {
                engine.release(&source_key(&self.id, *level));
            }
        }
        crate::perf::settle_soon();
    }
}

/// A read-only view of one photo's edit, from Develop, an agent session or the library record.
pub struct Edit<'a> {
    pub id: &'a str,
    pub current: &'a Settings,
    pub opened: Option<&'a Settings>,
    pub facts: Option<&'a Value>,
    pub film: Option<&'a FilmSettings>,
    pub history: &'a [Step],
    pub cursor: usize,
}

impl Edit<'_> {
    pub fn settings(&self) -> Value {
        self.current.to_value()
    }

    pub fn before(&self) -> Option<Value> {
        self.opened.map(Settings::to_value)
    }

    pub fn values(&self) -> HashMap<String, f64> {
        values_of(self.current)
    }
}

pub fn values_of(settings: &DevelopSettings) -> HashMap<String, f64> {
    core::values_of(settings).into_iter().map(|(id, v)| (id.to_string(), v)).collect()
}


/// What a call works on: the photo open in the window when the call took it (through Develop), or an agent's own
/// session of another photo.
pub enum On {
    Ui(Option<String>),
    Agent(Rc<RefCell<Session>>),
}

/// A call's hold on its photo: the window's lock when it acts on what the user sees, the photo's lock when it names
/// one. Calls on one photo run in order; calls on different photos run side by side.
pub struct Held {
    pub on: On,
    _photo: Option<OwnedMutexGuard<()>>,
    _ui: Option<Viewing>,
    expected: RefCell<Option<String>>,
}

/// A short name for exactly one photo's edit, for a change to require that it hasn't moved on since (`if_state`).
pub fn digest(id: &str, settings: &Value, film: Option<&FilmSettings>) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    settings.to_string().hash(&mut hasher);
    film.map(|f| f.normalized().to_value().to_string()).hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The window's lock, held by calls that drive what the user sees.
pub struct Viewing {
    _guard: OwnedMutexGuard<()>,
}

impl Viewing {
    fn new(guard: OwnedMutexGuard<()>) -> Viewing {
        Viewing { _guard: guard }
    }
}

fn ui_photo(driver: &Driver, cx: &mut AsyncApp) -> Option<String> {
    driver.read(cx, |a, cx| a.develop.read(cx).photo_id.clone()).flatten()
}

fn develop_edit<R>(driver: &Driver, cx: &mut AsyncApp, f: impl FnOnce(Edit<'_>) -> R) -> Option<R> {
    driver
        .read(cx, |a, cx| {
            let d = a.develop.read(cx);
            Some(f(Edit { id: d.photo_id.as_deref()?, current: d.settings.as_ref()?, opened: d.before.as_ref(), facts: d.facts.as_ref(), film: d.film.as_ref(), history: &d.history, cursor: d.cursor }))
        })
        .flatten()
}

fn session_edit<R>(s: &Session, f: impl FnOnce(Edit<'_>) -> R) -> R {
    f(Edit { id: &s.id, current: &s.settings, opened: Some(&s.before), facts: Some(&s.facts), film: s.film.as_ref(), history: &s.history, cursor: s.cursor })
}

/// Saves a session's edit to the photo's record and sidecar (which also redraws its thumbnail), keeping the flags,
/// rating and label the library has now.
fn persist(driver: &Driver, cx: &mut AsyncApp, s: &Session) -> Result<(), String> {
    let (id, folder, settings) = (s.id.clone(), s.folder.clone(), s.settings.clone());
    let film = s.film.as_ref().map(|f| f.normalized().to_value());
    driver
        .act(cx, move |a, cx| {
            a.library.update(cx, |l, cx| {
                if l.folder.as_ref() != Some(&folder) {
                    return Err(format!("the library moved to another folder, so {id} wasn't saved; photos folder {} again", folder.display()));
                }
                let state = l.record(&id).and_then(|r| r.state.clone()).ok_or_else(|| format!("{id} left the library"))?;
                l.persist(&id, PhotoState { settings, film, ..state }, cx);
                Ok(())
            })
        })
        .ok_or(GONE)?
}

impl Held {
    pub fn is_ui(&self) -> bool {
        matches!(self.on, On::Ui(_))
    }

    /// The id of the photo this call acts on.
    pub fn id(&self, _driver: &Driver, _cx: &mut AsyncApp) -> Option<String> {
        match &self.on {
            On::Ui(id) => id.clone(),
            On::Agent(s) => Some(s.borrow().id.clone()),
        }
    }

    // why: the user can open another photo while a call on the open one waits on a render or a solve; the call's
    // reads and changes stop there rather than land on the photo now in the window
    fn still_shown(&self, driver: &Driver, cx: &mut AsyncApp) -> Result<(), String> {
        let On::Ui(taken) = &self.on else { return Ok(()) };
        let taken = taken.as_deref().ok_or(NO_PHOTO)?;
        if ui_photo(driver, cx).as_deref() == Some(taken) {
            return Ok(());
        }
        Err(format!("the window moved off {taken} during this call, so nothing more was changed; call again with photo={taken}"))
    }

    /// Holds this call's changes to `state`: each fails, changing nothing, if the photo is then in any other state. Its
    /// own changes move the expectation along, so a call that changes the photo twice isn't stopped by itself.
    pub fn expect(&self, state: Option<String>) {
        *self.expected.borrow_mut() = state;
    }

    fn digest_now(&self, driver: &Driver, cx: &mut AsyncApp) -> Option<String> {
        self.read(driver, cx, |e| digest(e.id, &e.settings(), e.film))
    }

    // why: checked in the same main-thread turn as the change it guards, so nothing lands between the two
    pub fn ready(&self, driver: &Driver, cx: &mut AsyncApp) -> Result<(), String> {
        self.still_shown(driver, cx)?;
        if let On::Agent(s) = &self.on {
            let (id, invalidated) = {
                let s = s.borrow();
                (s.id.clone(), s.invalidated)
            };
            if invalidated {
                return Err(format!("{id} changed in the app during this call, so nothing more was changed; read status again"));
            }
            if ui_photo(driver, cx).as_deref() == Some(id.as_str()) {
                return Err(format!("{id} was opened in the window during this call, so nothing more was changed; call again"));
            }
        }
        let Some(expected) = self.expected.borrow().clone() else { return Ok(()) };
        let now = self.digest_now(driver, cx).ok_or(NO_PHOTO)?;
        if now == expected {
            return Ok(());
        }
        Err(format!("conflict: the photo is no longer in state {expected} (now {now}), so nothing was changed; read it again"))
    }

    fn committed(&self, driver: &Driver, cx: &mut AsyncApp) {
        if self.expected.borrow().is_some() {
            let now = self.digest_now(driver, cx);
            *self.expected.borrow_mut() = now;
        }
    }

    pub fn read<R>(&self, driver: &Driver, cx: &mut AsyncApp, f: impl FnOnce(Edit<'_>) -> R) -> Option<R> {
        match &self.on {
            On::Ui(_) => {
                self.still_shown(driver, cx).ok()?;
                develop_edit(driver, cx, f)
            }
            On::Agent(s) => Some(session_edit(&s.borrow(), f)),
        }
    }

    async fn changed(&self, driver: &Driver, cx: &mut AsyncApp) -> Result<(), String> {
        let On::Agent(s) = &self.on else { return Ok(()) };
        persist(driver, cx, &s.borrow())
    }

    /// Runs a LightCraft command as one history step when it changes the photo; returns its result and whether it did.
    pub async fn command(&self, driver: &Driver, cx: &mut AsyncApp, command: &str, params: Value, label: &str, key: &str) -> Result<(Value, bool), String> {
        self.ready(driver, cx)?;
        let s = match &self.on {
            On::Ui(_) => {
                let (command, label, key) = (command.to_string(), label.to_string(), key.to_string());
                let out = driver.develop(cx, move |d, cx| d.try_command(&command, params, &label, &key, cx)).ok_or(GONE)?;
                self.committed(driver, cx);
                return out;
            }
            On::Agent(s) => s.clone(),
        };
        let out = s.borrow_mut().try_command(command, &params, label, key)?;
        if out.1 {
            self.committed(driver, cx);
            self.changed(driver, cx).await?;
        }
        Ok(out)
    }

    /// Runs LightCraft `steps` as one history step (one undo), or changes nothing when any fails; returns each step's
    /// result. A step's `id` of [`ACTIVE_MASK`] names the mask the step before it left active.
    pub async fn run_commands_atomic(&self, driver: &Driver, cx: &mut AsyncApp, steps: &[(&str, Value)], label: &str, key: &str) -> Result<Vec<Value>, String> {
        self.ready(driver, cx)?;
        let s = match &self.on {
            On::Ui(_) => {
                let out = driver
                    .develop(cx, |d, cx| d.run_commands_atomic(steps, label, key, cx).ok_or_else(|| d.error.take().unwrap_or_else(|| NO_PHOTO.to_string())))
                    .ok_or(GONE)?;
                self.committed(driver, cx);
                return out;
            }
            On::Agent(s) => s.clone(),
        };
        let (results, changed) = s.borrow_mut().run_atomic(steps, label, key)?;
        if changed {
            self.committed(driver, cx);
            self.changed(driver, cx).await?;
        }
        Ok(results)
    }

    /// Puts `settings` in place of the photo's edit as one history step, keeping its film.
    pub async fn replace_settings(&self, driver: &Driver, cx: &mut AsyncApp, settings: Value, label: &str, key: &str) -> Result<(), String> {
        let film = self.read(driver, cx, |e| e.film.cloned()).ok_or(NO_PHOTO)?;
        self.restore(driver, cx, settings, film, label, key).await
    }

    pub async fn set_film(&self, driver: &Driver, cx: &mut AsyncApp, film: FilmSettings, label: &str, key: &str) -> Result<(), String> {
        self.ready(driver, cx)?;
        match &self.on {
            On::Ui(_) => {
                let (label, key) = (label.to_string(), key.to_string());
                driver.develop(cx, move |d, cx| d.edit_film(film, &label, &key, cx)).ok_or(GONE)?;
                self.committed(driver, cx);
            }
            On::Agent(s) => {
                let settings = s.borrow().settings.clone();
                s.borrow_mut().commit(settings, label, key, Some(film));
                self.committed(driver, cx);
                self.changed(driver, cx).await?;
            }
        }
        Ok(())
    }

    pub async fn go_to(&self, driver: &Driver, cx: &mut AsyncApp, index: usize) -> Result<(), String> {
        self.ready(driver, cx)?;
        match &self.on {
            On::Ui(_) => {
                driver.develop(cx, |d, cx| d.go_to(index, cx)).ok_or(GONE)?;
                self.committed(driver, cx);
            }
            On::Agent(s) => {
                s.borrow_mut().go_to(index)?;
                self.committed(driver, cx);
                self.changed(driver, cx).await?;
            }
        }
        Ok(())
    }

    pub async fn restore(&self, driver: &Driver, cx: &mut AsyncApp, settings: Value, film: Option<FilmSettings>, label: &str, key: &str) -> Result<(), String> {
        self.ready(driver, cx)?;
        let settings = Settings::parse(&settings)?;
        match &self.on {
            On::Ui(_) => {
                let (label, key) = (label.to_string(), key.to_string());
                driver.develop(cx, move |d, cx| d.restore(settings, film, &label, &key, cx)).ok_or(GONE)??;
                self.committed(driver, cx);
            }
            On::Agent(s) => {
                {
                    let mut session = s.borrow_mut();
                    session.open_commands(&settings)?;
                    session.commit(settings, label, key, film);
                }
                self.committed(driver, cx);
                self.changed(driver, cx).await?;
            }
        }
        Ok(())
    }

    pub async fn apply_profile(&self, driver: &Driver, cx: &mut AsyncApp, profile: &crate::ui::rail::store::Profile, amount: f64) -> Result<(), String> {
        let film = profile.film_look();
        let label = format!("Profile {}", profile.name);
        self.ready(driver, cx)?;
        match &self.on {
            On::Ui(_) => {
                let (id, partial) = (profile.id.clone(), profile.partial.clone());
                driver
                    .act(cx, move |a, cx| {
                        crate::ui::rail::store::set_amount(&mut a.rail, amount * 100.0);
                        a.develop.update(cx, |d, cx| d.apply_profile(&id, &partial, amount, &label, film, cx));
                        cx.notify();
                    })
                    .ok_or(GONE)?;
                self.committed(driver, cx);
            }
            On::Agent(s) => {
                s.borrow_mut().apply_profile(&profile.id, &profile.partial, amount, &label, film)?;
                self.committed(driver, cx);
                self.changed(driver, cx).await?;
            }
        }
        Ok(())
    }

    /// What an off-screen render of the photo needs, decoding it first if it isn't yet (`full`: at full size).
    pub async fn render_job(&self, driver: &Driver, cx: &mut AsyncApp, before: bool, full: bool) -> Result<RenderJob, String> {
        self.still_shown(driver, cx)?;
        let s = match &self.on {
            On::Ui(_) => {
                let job = develop_job(driver, cx, before, full).await?;
                self.still_shown(driver, cx)?;
                return Ok(job);
            }
            On::Agent(s) => s.clone(),
        };
        let level = if full && !s.borrow().small() { Level::Full } else { Level::Preview };
        let ready = |s: &Session| match level {
            Level::Preview => s.preview,
            Level::Full => s.full,
        };
        if !ready(&s.borrow()) {
            let (engine, path, facts, id) = {
                let s = s.borrow();
                (s.engine.clone(), s.path.clone(), s.facts.to_string(), s.id.clone())
            };
            let key = source_key(&id, level);
            let started = Instant::now();
            // why: the decode runs in the pool without the engine's lock, which is taken after, on this thread; an
            // agent waits on it like the loupe does, so it runs at the loupe's priority
            cx.background_spawn(async move {
                let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                let decoded = crate::perf::interactive(|| core::decode_vec(&facts, bytes, level.max_edge()))?;
                engine.lock().map_err(|e| e.to_string())?.insert(&key, decoded);
                Ok::<(), String>(())
            })
            .await?;
            eprintln!("mcp: agent session {id} decoded {} in {} ms", level.tag(), started.elapsed().as_millis());
            let mut session = s.borrow_mut();
            match level {
                Level::Full => session.full = true,
                Level::Preview => session.preview = true,
            }
        }
        let mut session = s.borrow_mut();
        let now = Instant::now();
        session.used = now;
        if level == Level::Full {
            session.full_used = now;
        }
        let job = RenderJob {
            engine: session.engine.clone(),
            key: source_key(&session.id, level),
            preview_key: source_key(&session.id, Level::Preview),
            settings: if before { session.before.clone() } else { session.settings.clone() },
            film: if before { None } else { render_film(session.film.as_ref()) },
            facts: session.facts.clone(),
            path: Some(session.path.clone()),
            before: Some(session.before.clone()),
        };
        Ok(job)
    }
}

async fn develop_job(driver: &Driver, cx: &mut AsyncApp, before: bool, full: bool) -> Result<RenderJob, String> {
    if ui_photo(driver, cx).is_none() {
        return Err(NO_PHOTO.into());
    }
    if full {
        driver.develop(cx, |d, cx| d.ensure_full(cx));
        if !driver.wait(cx, 120, |a, cx| a.develop.read(cx).full_ready()).await {
            return Err("the full-resolution decode didn't finish within 120 s".into());
        }
    }
    let level = if full { Level::Full } else { Level::Preview };
    let wanted = move |a: &crate::ui::app::FilmlabApp, cx: &gpui_kit::App| a.develop.read(cx).render_job(before, level).is_some_and(|j| j.is_full() || !full);
    if !driver.wait(cx, 60, wanted).await {
        return Err("the photo isn't decoded yet".into());
    }
    driver.read(cx, |a, cx| a.develop.read(cx).render_job(before, level)).flatten().ok_or_else(|| "the photo closed".into())
}

struct KeptShot {
    id: String,
    look: u64,
    at: Instant,
    shot: Arc<Shot>,
}

#[derive(Default)]
struct KeptShots {
    shots: VecDeque<KeptShot>,
    bytes: usize,
}

impl KeptShots {
    fn get(&mut self, id: &str, look: u64) -> Option<Arc<Shot>> {
        let at = self.shots.iter().position(|s| s.id == id && s.look == look)?;
        let mut used = self.shots.remove(at)?;
        used.at = Instant::now();
        let shot = used.shot.clone();
        self.shots.push_back(used);
        Some(shot)
    }

    fn keep(&mut self, id: &str, look: u64, shot: Arc<Shot>) {
        self.retain(|s| !(s.id == id && s.look == look));
        self.bytes += shot.rgba.len();
        self.shots.push_back(KeptShot { id: id.to_string(), look, at: Instant::now(), shot });
        while self.shots.len() > KEPT || (self.bytes > KEPT_BYTES && self.shots.len() > 1) {
            let Some(oldest) = self.shots.pop_front() else { break };
            self.bytes -= oldest.shot.rgba.len();
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&KeptShot) -> bool) {
        self.shots.retain(|s| keep(s));
        self.bytes = self.shots.iter().map(|s| s.shot.rgba.len()).sum();
    }

    fn clear(&mut self) {
        self.shots.clear();
        self.bytes = 0;
    }

    fn is_empty(&self) -> bool {
        self.shots.is_empty()
    }
}

/// A mask change worked out without being made: the edit it would leave, for the photo in the state it was worked
/// out from, so it can be looked at again and then made as it is, without running its models a second time.
#[derive(Clone)]
pub struct Trial {
    pub photo_id: String,
    pub base_state: String,
    pub mask_id: u32,
    pub settings: Value,
    pub film: Option<FilmSettings>,
    pub method: Option<String>,
    pub fallback_reason: Option<String>,
}

impl Trial {
    /// Refuses the trial for a photo other than its own or once the photo has moved on from its state.
    pub fn fresh(&self, handle: &str, photo_id: &str, state: &str) -> Result<(), String> {
        if self.photo_id != photo_id {
            return Err(format!("trial {handle} was made for {}, not {photo_id}; give photo {} or make a new trial", self.photo_id, self.photo_id));
        }
        if self.base_state != state {
            return Err(format!("conflict: trial {handle} was made from state {} and {photo_id} is now {state}; run look compare with the patch again", self.base_state));
        }
        Ok(())
    }
}

struct KeptTrial {
    handle: String,
    at: Instant,
    trial: Trial,
}

/// Every agent call's way to its photo: the window's lock, a lock per photo, and the live off-screen sessions.
#[derive(Default)]
pub struct Hub {
    ui: Arc<Queue<()>>,
    locks: RefCell<HashMap<String, Arc<Queue<()>>>>,
    sessions: RefCell<Vec<Rc<RefCell<Session>>>>,
    sweeping: Cell<bool>,
    shots: RefCell<KeptShots>,
    folder: RefCell<Option<PathBuf>>,
    budget: Budget,
    requests: RefCell<VecDeque<Request>>,
    trials: RefCell<VecDeque<KeptTrial>>,
    trial_count: Cell<u64>,
    last_call: Cell<Option<Instant>>,
}

/// A call that named itself with a request id: its arguments, and its answer once it has one.
struct Request {
    key: String,
    body: String,
    answer: Option<Output>,
    at: Instant,
}

/// How many named requests' answers are kept for a repeat.
const REMEMBERED: usize = 256;

struct Budget(Semaphore);

impl Default for Budget {
    fn default() -> Budget {
        Budget(Semaphore::new(AT_ONCE))
    }
}

impl Hub {
    fn lock_of(&self, id: &str) -> Arc<Queue<()>> {
        self.locks.borrow_mut().entry(id.to_string()).or_default().clone()
    }

    /// Waits for the window: for calls that drive what the user sees.
    pub async fn window(&self) -> Viewing {
        Viewing::new(self.ui.clone().lock_owned().await)
    }

    /// Waits for the photo's earlier calls to finish.
    pub async fn photo(&self, id: &str) -> OwnedMutexGuard<()> {
        self.lock_of(id).lock_owned().await
    }

    /// Waits for a turn at the work on several photos, which every caller shares, so two batches don't decode twice
    /// as many photos as fit; calls on one photo don't take a turn.
    pub async fn turn(&self) -> Option<SemaphorePermit<'_>> {
        self.last_call.set(Some(Instant::now()));
        self.budget.0.acquire().await.ok()
    }

    /// A named request: its arguments and, once it has finished, its answer.
    pub fn request(&self, key: &str) -> Option<(String, Option<Output>)> {
        self.requests.borrow().iter().find(|r| r.key == key).map(|r| (r.body.clone(), r.answer.clone()))
    }

    pub fn start_request(&self, key: &str, body: &str) {
        let mut requests = self.requests.borrow_mut();
        requests.push_back(Request { key: key.to_string(), body: body.to_string(), answer: None, at: Instant::now() });
        while requests.len() > REMEMBERED {
            let Some(done) = requests.iter().position(|r| r.answer.is_some()) else { break };
            requests.remove(done);
        }
    }

    pub fn finish_request(&self, key: &str, answer: Output) {
        if let Some(r) = self.requests.borrow_mut().iter_mut().find(|r| r.key == key) {
            r.answer = Some(answer);
            r.at = Instant::now();
        }
    }

    /// A render the hub kept of a photo, by the hash of its decode, edit and size.
    pub fn kept(&self, id: &str, look: u64) -> Option<Arc<Shot>> {
        self.shots.borrow_mut().get(id, look)
    }

    /// Keeps a render for the next call that needs the same one, such as the state before an agent's next change.
    pub fn keep(&self, id: &str, look: u64, shot: Arc<Shot>) {
        self.shots.borrow_mut().keep(id, look, shot);
    }

    /// Keeps a mask trial for a later look or commit; its handle.
    pub fn store_trial(&self, trial: Trial) -> String {
        let n = self.trial_count.get() + 1;
        self.trial_count.set(n);
        let handle = format!("mT{n}");
        let mut trials = self.trials.borrow_mut();
        trials.retain(|t| t.at.elapsed() <= TRIAL_IDLE);
        trials.push_back(KeptTrial { handle: handle.clone(), at: Instant::now(), trial });
        while trials.len() > TRIALS {
            trials.pop_front();
        }
        handle
    }

    /// The trial a handle names, while it lives.
    pub fn get_trial(&self, handle: &str) -> Result<Trial, String> {
        let mut trials = self.trials.borrow_mut();
        trials.retain(|t| t.at.elapsed() <= TRIAL_IDLE);
        trials.iter().find(|t| t.handle == handle).map(|t| t.trial.clone()).ok_or_else(|| unknown_trial(handle))
    }

    /// The trial a handle names, given up by the hub: a trial is made once.
    pub fn take_trial(&self, handle: &str) -> Result<Trial, String> {
        let mut trials = self.trials.borrow_mut();
        trials.retain(|t| t.at.elapsed() <= TRIAL_IDLE);
        let at = trials.iter().position(|t| t.handle == handle).ok_or_else(|| unknown_trial(handle))?;
        trials.remove(at).map(|t| t.trial).ok_or_else(|| unknown_trial(handle))
    }

    /// The photos agents have open off screen, most recently used last.
    pub fn live(&self) -> Vec<String> {
        self.sessions.borrow().iter().map(|s| s.borrow().id.clone()).collect()
    }

    fn find(&self, id: &str) -> Option<Rc<RefCell<Session>>> {
        self.sessions.borrow().iter().find(|s| s.borrow().id == id).cloned()
    }

    /// The photo's session, if it belongs to the open folder. Ids are file names, so a session left from another
    /// folder can carry the same id; it is closed instead of being read, written or handed over.
    fn current(&self, driver: &Driver, cx: &mut AsyncApp, id: &str) -> Option<Rc<RefCell<Session>>> {
        let s = self.find(id)?;
        let folder = driver.read(cx, |a, cx| a.library.read(cx).folder.clone()).flatten();
        if folder.as_ref() == Some(&s.borrow().folder) {
            return Some(s);
        }
        drop(s);
        self.close(cx, id, "the folder changed");
        None
    }

    /// Takes the call's photo: the open one (`photo` omitted or naming it) through Develop, any other through its
    /// own session. Locks go window first, then photo, so two calls never wait on each other; a call on the open
    /// photo also waits for a session call on it that was running when the user opened it, and takes over its history.
    pub async fn hold(self: &Rc<Self>, driver: &Driver, cx: &mut AsyncApp, photo: Option<&str>) -> Result<Held, String> {
        self.last_call.set(Some(Instant::now()));
        self.sweep_soon(driver, cx);
        if let Some(id) = photo {
            let known = driver.read(cx, |a, cx| a.library.read(cx).record(id).is_some()).ok_or(GONE)?;
            if !known {
                return Err(format!("no photo {id} in the open folder; photos list gives the ids"));
            }
        }
        loop {
            let shown = ui_photo(driver, cx);
            let target = photo.map(str::to_string).or_else(|| shown.clone());
            let ui = if photo.is_none() || shown == target { Some(self.window().await) } else { None };
            let lock = match &target {
                Some(id) => Some(self.photo(id).await),
                None => None,
            };
            let now = ui_photo(driver, cx);
            if now == target && ui.is_some() {
                if let Some(id) = &now {
                    self.hand_over(driver, cx, id);
                }
                self.sweep_soon(driver, cx);
                return Ok(Held { on: On::Ui(now), _photo: lock, _ui: ui, expected: RefCell::default() });
            }
            if let (Some(id), false) = (photo, now == target) {
                let session = self.session(driver, cx, id)?;
                return Ok(Held { on: On::Agent(session), _photo: lock, _ui: None, expected: RefCell::default() });
            }
        }
    }

    fn session(self: &Rc<Self>, driver: &Driver, cx: &mut AsyncApp, id: &str) -> Result<Rc<RefCell<Session>>, String> {
        if let Some(s) = self.current(driver, cx, id) {
            s.borrow_mut().used = Instant::now();
            let mut sessions = self.sessions.borrow_mut();
            sessions.retain(|x| !Rc::ptr_eq(x, &s));
            sessions.push(s.clone());
            return Ok(s);
        }
        let opened = driver
            .read(cx, |a, cx| {
                let l = a.library.read(cx);
                let folder = l.folder.clone().ok_or("no folder is open; photos folder first")?;
                Session::open(l.record(id).ok_or_else(|| format!("no photo {id} in the open folder"))?, folder)
            })
            .ok_or(GONE)??;
        let session = Rc::new(RefCell::new(opened));
        self.sessions.borrow_mut().push(session.clone());
        self.evict(cx);
        eprintln!("mcp: agent session {id} opened ({} live)", self.sessions.borrow().len());
        self.sweep_soon(driver, cx);
        Ok(session)
    }

    // why: the least recently used idle sessions go first; a busy one stays until its call ends and the sweep sees it
    fn evict(&self, cx: &mut AsyncApp) {
        let idle = |s: &Rc<RefCell<Session>>| self.lock_of(&s.borrow().id).try_lock().is_ok();
        let over = self.sessions.borrow().len().saturating_sub(SESSIONS);
        let closing: Vec<String> = self.sessions.borrow().iter().filter(|s| idle(s)).take(over).map(|s| s.borrow().id.clone()).collect();
        for id in closing {
            self.close(cx, &id, "over the limit");
        }
        let decoded: Vec<Rc<RefCell<Session>>> = self.sessions.borrow().iter().filter(|s| s.borrow().decoded()).cloned().collect();
        let over = decoded.len().saturating_sub(LIVE);
        for s in decoded.iter().filter(|s| idle(s)).take(over) {
            s.borrow_mut().let_go(&[Level::Preview, Level::Full]);
        }
    }

    fn close(&self, cx: &mut AsyncApp, id: &str, why: &str) {
        let Some(s) = self.find(id) else { return };
        self.sessions.borrow_mut().retain(|x| !Rc::ptr_eq(x, &s));
        let engine = s.borrow().engine.clone();
        drop(s);
        eprintln!("mcp: agent session {id} closed, {why} ({} live)", self.sessions.borrow().len());
        // why: the decodes are tens to hundreds of MB; they are freed off the main thread and handed back to macOS
        cx.background_spawn(async move {
            drop(engine);
            crate::perf::settle_soon();
        })
        .detach();
    }

    /// Ends the photo's session once the window shows it, giving Develop the session's history so the user can undo
    /// the agent's steps, and its latest state if a change landed after Develop read the library. The caller holds
    /// the photo's lock (or knows no call is running on it).
    pub fn hand_over(&self, driver: &Driver, cx: &mut AsyncApp, id: &str) {
        let Some(s) = self.current(driver, cx, id) else { return };
        let (history, cursor, settings, film) = {
            let s = s.borrow();
            (s.history.clone(), s.cursor, s.settings.clone(), s.film.as_ref().map(FilmSettings::normalized))
        };
        let photo = id.to_string();
        driver.develop(cx, move |d, cx| {
            if d.photo_id.as_deref() != Some(photo.as_str()) || d.history.len() != 1 {
                return;
            }
            let same = d.settings.as_ref() == Some(&settings) && d.film.as_ref().map(FilmSettings::normalized) == film;
            d.history = history;
            if same {
                d.cursor = cursor;
                d.remark();
                cx.notify();
            } else {
                d.go_to(cursor, cx);
            }
        });
        self.close(cx, id, "now open in the window");
    }

    pub async fn close_all(&self, cx: &mut AsyncApp) {
        self.shots.borrow_mut().clear();
        self.trials.borrow_mut().clear();
        for id in self.live() {
            let _lock = self.photo(&id).await;
            self.close(cx, &id, "the folder changed");
        }
    }

    pub fn invalidate_photos(self: &Rc<Self>, ids: Vec<String>, why: &'static str, cx: &mut gpui_kit::App) {
        if ids.is_empty() {
            return;
        }
        self.shots.borrow_mut().retain(|s| !ids.contains(&s.id));
        self.trials.borrow_mut().retain(|t| !ids.contains(&t.trial.photo_id));
        let mut deferred = Vec::new();
        for id in ids {
            let Some(session) = self.find(&id) else { continue };
            session.borrow_mut().invalidated = true;
            self.sessions.borrow_mut().retain(|x| !Rc::ptr_eq(x, &session));
            let engine = session.borrow().engine.clone();
            drop(session);
            eprintln!("mcp: agent session {id} closed, {why} ({} live)", self.sessions.borrow().len());
            let lock = self.lock_of(&id);
            if lock.try_lock().is_ok() {
                cx.background_spawn(async move {
                    drop(engine);
                    crate::perf::settle_soon();
                })
                .detach();
            } else {
                deferred.push((id, engine));
            }
        }
        if deferred.is_empty() {
            return;
        }
        let hub = self.clone();
        cx.spawn(async move |cx| {
            for (id, engine) in deferred {
                let _lock = hub.photo(&id).await;
                hub.shots.borrow_mut().retain(|s| s.id != id);
                cx.background_spawn(async move {
                    drop(engine);
                    crate::perf::settle_soon();
                })
                .detach();
            }
        })
        .detach();
    }

    fn sweep_soon(self: &Rc<Self>, driver: &Driver, cx: &mut AsyncApp) {
        if self.sweeping.replace(true) {
            return;
        }
        let (hub, driver) = (self.clone(), driver.clone());
        cx.spawn(async move |cx| {
            while !hub.sessions.borrow().is_empty()
                || !hub.shots.borrow().is_empty()
                || !hub.requests.borrow().is_empty()
                || !hub.trials.borrow().is_empty()
                || hub.last_call.get().is_some()
            {
                cx.background_executor().timer(SWEEP).await;
                hub.sweep(&driver, cx);
            }
            hub.sweeping.set(false);
        })
        .detach();
    }

    fn sweep(&self, driver: &Driver, cx: &mut AsyncApp) {
        let shown = ui_photo(driver, cx);
        let folder = driver.read(cx, |a, cx| a.library.read(cx).folder.clone()).flatten();
        if *self.folder.borrow() != folder {
            *self.folder.borrow_mut() = folder.clone();
            self.shots.borrow_mut().clear();
        }
        let had_shots = !self.shots.borrow().is_empty();
        self.shots.borrow_mut().retain(|s| s.at.elapsed() <= SHOT_IDLE);
        let dropped_shots = had_shots && self.shots.borrow().is_empty();
        let trials_before = self.trials.borrow().len();
        self.trials.borrow_mut().retain(|t| t.at.elapsed() <= TRIAL_IDLE);
        let dropped_trials = self.trials.borrow().len() < trials_before;
        self.requests.borrow_mut().retain(|r| r.answer.is_none() || r.at.elapsed() <= IDLE);
        for id in self.live() {
            let lock = self.lock_of(&id);
            let Ok(_held) = lock.try_lock() else { continue };
            let Some(s) = self.find(&id) else { continue };
            let (idle, stale, full_idle, preview_idle) = {
                let s = s.borrow();
                (s.used.elapsed() > IDLE, folder.as_ref() != Some(&s.folder), s.full && s.full_used.elapsed() > FULL_IDLE, s.preview && s.used.elapsed() > PREVIEW_IDLE)
            };
            if stale {
                self.close(cx, &id, "the folder changed");
            } else if shown.as_deref() == Some(id.as_str()) {
                self.hand_over(driver, cx, &id);
            } else if idle {
                self.close(cx, &id, "idle");
            } else if full_idle || preview_idle {
                // why: an agent's session keeps its history until it closes, but its decodes (tens of MB, hundreds
                // at full size) only while it's being worked on
                let gone: &[Level] = if preview_idle { &[Level::Preview, Level::Full] } else { &[Level::Full] };
                s.borrow_mut().let_go(gone);
            }
        }
        self.locks.borrow_mut().retain(|_, lock| Arc::strong_count(lock) > 1 || lock.try_lock().is_err());
        if dropped_shots && self.ui.try_lock().is_ok() {
            driver.develop(cx, |d, cx| d.forget_mcp(cx));
        }
        // why: a decode or render leaves its scratch memory with the pool threads, as Develop's do, until handed back
        if dropped_shots || dropped_trials || self.sessions.borrow().iter().any(|s| s.borrow().used.elapsed() < SWEEP * 2) {
            crate::perf::settle_soon();
        }
        self.release_models_when_idle();
    }

    /// Lets go of SAM 3's worker and the Core ML models once no agent call has run for `MODELS_IDLE`: a batch
    /// of agent calls loads them with nothing in Develop to schedule their unload.
    fn release_models_when_idle(&self) {
        let held = self.ui.try_lock().is_err() || self.locks.borrow().values().any(|lock| lock.try_lock().is_err());
        if held {
            self.last_call.set(Some(Instant::now()));
            return;
        }
        if !self.last_call.get().is_some_and(|at| at.elapsed() >= MODELS_IDLE) {
            return;
        }
        self.last_call.set(None);
        eprintln!("mcp: no agent calls for {}s; releasing AI models", MODELS_IDLE.as_secs());
        crate::semantics::release_models();
        crate::perf::settle_soon();
    }

    /// Hands a photo over once the user opens it in the window, after any running call on it ends.
    pub fn watch(self: &Rc<Self>, driver: &Driver, cx: &mut AsyncApp, id: String) {
        if self.find(&id).is_none() {
            return;
        }
        let (hub, driver) = (self.clone(), driver.clone());
        cx.spawn(async move |cx| {
            let _lock = hub.photo(&id).await;
            if ui_photo(&driver, cx).as_deref() == Some(id.as_str()) {
                hub.hand_over(&driver, cx, &id);
            }
        })
        .detach();
    }

    /// Reads a photo's edit without waiting on any call: Develop's for the open photo, a session's, or the library's.
    pub fn peek<R>(&self, driver: &Driver, cx: &mut AsyncApp, photo: Option<&str>, f: impl FnOnce(Edit<'_>) -> R) -> Result<R, String> {
        let Some(id) = photo.filter(|id| ui_photo(driver, cx).as_deref() != Some(*id)) else {
            return develop_edit(driver, cx, f).ok_or_else(|| NO_PHOTO.into());
        };
        if let Some(s) = self.current(driver, cx, id) {
            return Ok(session_edit(&s.borrow(), f));
        }
        driver
            .read(cx, |a, cx| {
                let record = a.library.read(cx).record(id).ok_or_else(|| format!("no photo {id} in the open folder; photos list gives the ids"))?;
                let (Some(probed), Some(state)) = (&record.probed, &record.state) else { return Err(format!("{id} is still being indexed; try again in a moment")) };
                let film = state.film();
                Ok(f(Edit { id, current: &state.settings, opened: Some(&probed.defaults), facts: Some(&probed.facts), film: film.as_ref(), history: &[], cursor: 0 }))
            })
            .ok_or(GONE)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_to_a_bypassed_print_still_change_the_photo_state() {
        let mut film = FilmSettings { physical: Some(crate::film::PhysicalStock::TriX400.preset()), bypass: true, ..FilmSettings::default() };
        let state = |f: &FilmSettings| digest("print", &Value::Null, Some(f));
        let initial = state(&film);
        film.physical.as_mut().unwrap().push_stops = 0.5;
        assert!(render_film(Some(&film)).is_none());
        assert_ne!(state(&film), initial);
        let saved = FilmSettings::of(&film.to_value()).unwrap();
        assert_eq!(state(&saved), state(&film));
        assert_eq!(saved.physical_for(Some(crate::film::PhysicalStock::TriX400)).push_stops, 0.5);
        assert_eq!(saved.physical_for(Some(crate::film::PhysicalStock::CineStill800T)).push_stops, 0.0);
    }

    fn shot(bytes: usize) -> Arc<Shot> {
        Arc::new(Shot { rgba: vec![0; bytes], width: (bytes / 4) as u32, height: 1 })
    }

    #[test]
    fn kept_renders_stay_within_their_byte_and_count_budgets_keeping_the_newest_and_the_last_read() {
        let mut kept = KeptShots::default();
        for look in 0..8 {
            kept.keep("a", look, shot(KEPT_BYTES / 3));
        }
        assert_eq!(kept.shots.len(), 3);
        assert!(kept.bytes <= KEPT_BYTES);
        assert!(kept.get("a", 7).is_some());
        assert!(kept.get("a", 4).is_none());
        kept.keep("b", 0, shot(KEPT_BYTES * 2));
        assert_eq!(kept.shots.len(), 1);
        assert!(kept.get("b", 0).is_some());
        kept.clear();
        for look in 0..KEPT as u64 {
            kept.keep("a", look, shot(64));
        }
        assert!(kept.get("a", 0).is_some());
        kept.keep("a", 999, shot(64));
        assert_eq!(kept.shots.len(), KEPT);
        assert!(kept.get("a", 0).is_some());
        assert!(kept.get("a", 1).is_none());
        assert_eq!(kept.bytes, KEPT * 64);
    }

    #[test]
    fn keeping_a_render_again_replaces_it_and_dropping_one_frees_its_bytes() {
        let mut kept = KeptShots::default();
        kept.keep("a", 1, shot(100));
        kept.keep("a", 1, shot(40));
        kept.keep("b", 1, shot(60));
        assert_eq!((kept.shots.len(), kept.bytes), (2, 100));
        kept.retain(|s| s.id != "a");
        assert_eq!((kept.shots.len(), kept.bytes), (1, 60));
        kept.clear();
        assert!(kept.is_empty() && kept.bytes == 0);
    }

    #[test]
    fn control_values_read_from_typed_settings_match_the_engines_json_answer() {
        let mut settings = DevelopSettings::default();
        settings.light.exposure = 0.7;
        settings.light.contrast = -12.0;
        settings.color.saturation = 15.0;
        let typed = values_of(&settings);
        let text = core::control_values(&serde_json::to_string(&settings).expect("serializes")).expect("reads");
        let through_json: HashMap<String, f64> = serde_json::from_str(&text).expect("parses");
        assert_eq!(typed, through_json);
        assert_eq!(typed.get("light.exposure"), Some(&0.7));
    }
}
