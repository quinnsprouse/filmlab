use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use gpui_kit::{FontFeatures, Hsla, rgba};

use crate::preferences::{Appearance, Backdrop};

static LIGHT_CHROME: AtomicBool = AtomicBool::new(false);
static BACKDROP_MODE: AtomicU8 = AtomicU8::new(1);

fn c(hex: u32) -> Hsla {
    Hsla::from(rgba(hex))
}

fn ink(alpha: f32) -> Hsla {
    if LIGHT_CHROME.load(Ordering::Relaxed) {
        Hsla { h: 0.0, s: 0.0, l: 0.06, a: alpha }
    } else {
        Hsla { h: 0.0, s: 0.0, l: 1.0, a: alpha }
    }
}

pub fn set_light_chrome(light: bool) {
    LIGHT_CHROME.store(light, Ordering::Relaxed);
}

pub fn is_light_chrome() -> bool {
    LIGHT_CHROME.load(Ordering::Relaxed)
}

pub fn set_backdrop(backdrop: Backdrop) {
    let code = match backdrop {
        Backdrop::Black => 0,
        Backdrop::Dark => 1,
        Backdrop::Gray => 2,
        Backdrop::White => 3,
    };
    BACKDROP_MODE.store(code, Ordering::Relaxed);
}

pub fn backdrop_rgb() -> [f64; 3] {
    match BACKDROP_MODE.load(Ordering::Relaxed) {
        0 => Backdrop::Black.rgb(),
        2 => Backdrop::Gray.rgb(),
        3 => Backdrop::White.rgb(),
        _ => Backdrop::Dark.rgb(),
    }
}

pub fn browse_background_rgb() -> [f64; 3] {
    if is_light_chrome() {
        [0.935, 0.935, 0.945]
    } else {
        BACKGROUND
    }
}

pub fn resolve_light(appearance: Appearance, system_is_dark: bool) -> bool {
    match appearance {
        Appearance::Dark => false,
        Appearance::Light => true,
        Appearance::System => !system_is_dark,
    }
}

pub const FONT: &str = "Open Runde";
pub const BACKGROUND: [f64; 3] = [0.055, 0.055, 0.06];
pub const ROW: f32 = 36.0;
pub const RADIUS: f32 = 8.0;
pub const GAP: f32 = 6.0;

pub fn tabular() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".into(), 1)]))
}

pub fn primary() -> Hsla {
    ink(0.95)
}

pub fn secondary() -> Hsla {
    ink(0.7)
}

pub fn tertiary() -> Hsla {
    ink(0.48)
}

pub fn label() -> Hsla {
    ink(0.7)
}

pub fn focus() -> Hsla {
    ink(1.0)
}

pub fn surface() -> Hsla {
    ink(if is_light_chrome() { 0.06 } else { 0.05 })
}

pub fn surface_hover() -> Hsla {
    ink(if is_light_chrome() { 0.11 } else { 0.1 })
}

pub fn fill() -> Hsla {
    ink(if is_light_chrome() { 0.12 } else { 0.11 })
}

pub fn fill_active() -> Hsla {
    ink(if is_light_chrome() { 0.18 } else { 0.15 })
}

pub fn hashmark() -> Hsla {
    ink(0.15)
}

pub fn handle() -> Hsla {
    ink(0.95)
}

pub fn divider() -> Hsla {
    ink(0.08)
}

pub fn track() -> Hsla {
    ink(0.12)
}

pub fn thumb() -> Hsla {
    if is_light_chrome() {
        Hsla { h: 0.0, s: 0.0, l: 1.0, a: 0.98 }
    } else {
        ink(0.95)
    }
}

pub fn ring() -> Hsla {
    ink(0.85)
}

pub fn outline() -> Hsla {
    ink(0.12)
}

pub fn puck_outline() -> Hsla {
    Hsla { h: 0.0, s: 0.0, l: 0.0, a: 0.35 }
}

pub fn hover() -> Hsla {
    ink(0.08)
}

pub fn selected() -> Hsla {
    ink(0.14)
}

pub fn separator() -> Hsla {
    ink(0.08)
}

pub fn accent() -> Hsla {
    if is_light_chrome() {
        c(0xb86800ff)
    } else {
        c(0xffb340ff)
    }
}

pub fn danger() -> Hsla {
    if is_light_chrome() {
        c(0xd93025ff)
    } else {
        c(0xff6b5eff)
    }
}

pub fn backdrop() -> Hsla {
    if is_light_chrome() {
        c(0xf2f2f5ff)
    } else {
        c(0x0e0e0fff)
    }
}

pub fn sheet_bg() -> Hsla {
    if is_light_chrome() {
        Hsla { h: 0.0, s: 0.0, l: 0.96, a: 0.88 }
    } else {
        Hsla { h: 0.0, s: 0.0, l: 0.1, a: 0.78 }
    }
}

pub fn label_color(name: &str) -> Option<Hsla> {
    match name {
        "red" => Some(c(0xff5a52ff)),
        "yellow" => Some(c(0xf5c43dff)),
        "green" => Some(c(0x4cd964ff)),
        "blue" => Some(c(0x4aa3ffff)),
        "purple" => Some(c(0xbf7affff)),
        _ => None,
    }
}
