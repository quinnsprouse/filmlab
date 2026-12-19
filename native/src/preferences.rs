use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};

use crate::files;

const MAX_RECENT_FOLDERS: usize = 8;
const MAX_RECENT_DESTINATIONS: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Appearance {
    #[default]
    Dark,
    Light,
    System,
}

impl Appearance {
    pub fn label(self) -> &'static str {
        match self {
            Appearance::System => "System",
            Appearance::Dark => "Dark",
            Appearance::Light => "Light",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Backdrop {
    Black,
    #[default]
    Dark,
    Gray,
    White,
}

impl Backdrop {
    pub fn label(self) -> &'static str {
        match self {
            Backdrop::Black => "Black",
            Backdrop::Dark => "Dark",
            Backdrop::Gray => "18% Gray",
            Backdrop::White => "Paper White",
        }
    }

    pub fn rgb(self) -> [f64; 3] {
        match self {
            Backdrop::Black => [0.0, 0.0, 0.0],
            Backdrop::Dark => [0.055, 0.055, 0.06],
            Backdrop::Gray => [0.18, 0.18, 0.185],
            Backdrop::White => [0.94, 0.94, 0.935],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowFrame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub appearance: Appearance,
    #[serde(default)]
    pub backdrop: Backdrop,
    #[serde(default = "yes")]
    pub reopen_last_folder: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filmvision_dir: Option<PathBuf>,
    #[serde(default = "yes")]
    pub mcp_enabled: bool,
    #[serde(default = "default_mcp_port")]
    pub mcp_port: u16,
    #[serde(default)]
    pub use_cpu_renderer: bool,
    #[serde(default)]
    pub include_subfolders: bool,
    #[serde(default = "default_copy_groups")]
    pub copy_groups: Vec<String>,
    #[serde(default)]
    pub recent_export_destinations: Vec<PathBuf>,
}

fn yes() -> bool {
    true
}

fn default_mcp_port() -> u16 {
    crate::mcp::DEFAULT_PORT
}

pub fn default_copy_groups() -> Vec<String> {
    vec![
        "whiteBalance".into(),
        "light".into(),
        "toneCurve".into(),
        "color".into(),
        "colorMixer".into(),
        "colorGrading".into(),
        "effects".into(),
        "vignette".into(),
        "detail".into(),
        "optics".into(),
        "calibration".into(),
        "film".into(),
    ]
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            appearance: Appearance::Dark,
            backdrop: Backdrop::Dark,
            reopen_last_folder: true,
            filmvision_dir: None,
            mcp_enabled: true,
            mcp_port: default_mcp_port(),
            use_cpu_renderer: false,
            include_subfolders: false,
            copy_groups: default_copy_groups(),
            recent_export_destinations: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSessionState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_folders: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowFrame>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_step: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_open: Option<bool>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub open_sections: HashMap<String, bool>,
}

struct Store {
    config: AppConfig,
    session: AppSessionState,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store { config: load_config_disk(), session: load_session_disk() }));

fn support_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/Filmlab"))
}

fn config_path() -> Option<PathBuf> {
    Some(support_dir()?.join("settings.json"))
}

fn session_path() -> Option<PathBuf> {
    Some(support_dir()?.join("state.json"))
}

fn load_config_disk() -> AppConfig {
    config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn load_session_disk() -> AppSessionState {
    session_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_json_soon(path: Option<PathBuf>, value: &impl Serialize) {
    let Some(path) = path else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(value) {
        files::write_atomic_soon(path, bytes);
    }
}

fn save_json_now(path: Option<PathBuf>, value: &impl Serialize) {
    let Some(path) = path else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(value) {
        let _ = files::write_atomic(&path, &bytes);
    }
}

pub fn config() -> AppConfig {
    STORE.lock().unwrap_or_else(|e| e.into_inner()).config.clone()
}

pub fn update_config(f: impl FnOnce(&mut AppConfig)) -> AppConfig {
    let mut store = STORE.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut store.config);
    let next = store.config.clone();
    drop(store);
    save_json_soon(config_path(), &next);
    next
}

pub fn session() -> AppSessionState {
    STORE.lock().unwrap_or_else(|e| e.into_inner()).session.clone()
}

pub fn update_session(f: impl FnOnce(&mut AppSessionState)) {
    let mut store = STORE.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut store.session);
    let next = store.session.clone();
    drop(store);
    save_json_soon(session_path(), &next);
}

pub fn remember_folder(folder: &Path, photo: Option<&str>) {
    update_session(|s| {
        s.folder = Some(folder.to_path_buf());
        s.photo = photo.map(str::to_string);
        s.recent_folders.retain(|p| p != folder);
        s.recent_folders.insert(0, folder.to_path_buf());
        s.recent_folders.truncate(MAX_RECENT_FOLDERS);
    });
}

pub fn remember_export_destination(dir: &Path) {
    update_config(|c| {
        c.recent_export_destinations.retain(|p| p != dir);
        c.recent_export_destinations.insert(0, dir.to_path_buf());
        c.recent_export_destinations.truncate(MAX_RECENT_DESTINATIONS);
    });
}

pub fn last_session() -> Option<(PathBuf, Option<String>)> {
    let cfg = config();
    if !cfg.reopen_last_folder {
        return None;
    }
    let s = session();
    let folder = s.folder?;
    folder.is_dir().then_some((folder, s.photo))
}

pub fn flush_now() {
    let (cfg, sess) = {
        let store = STORE.lock().unwrap_or_else(|e| e.into_inner());
        (store.config.clone(), store.session.clone())
    };
    save_json_now(config_path(), &cfg);
    save_json_now(session_path(), &sess);
}
