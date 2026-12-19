mod draw;
mod geometry;
mod overlay;
mod panel;
mod spots;

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::*;

use self::draw::Strokes;
use self::geometry::{Grip, SpotShape};
use self::overlay::Gesture;
use self::spots::{Mode, Spot, V};
use crate::ui::app::FilmlabApp;

pub use self::overlay::overlay;
pub use self::panel::panel;

struct Brush {
    mode: Mode,
    size: f64,
    feather: f64,
    opacity: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum HealTab {
    #[default]
    Spot,
    RedEye,
}

pub struct State {
    tab: HealTab,
    brush: Brush,
    eye_pet: bool,
    eye_selected: Option<usize>,
    eye_drag: Option<(V, V)>,
    message: Option<String>,
    selection: Option<(String, usize)>,
    hover: Option<V>,
    gesture: Option<Gesture>,
    paint: Vec<V>,
    grips: Vec<Grip>,
    focus: Option<FocusHandle>,
    adds: u32,
    seen: RefCell<Option<Seen>>,
    shapes: Option<Shapes>,
}

/// The open photo's spots as of a develop revision.
struct Seen {
    revision: u64,
    spots: Rc<[Spot]>,
}

/// The spots as drawn on a frame of `frame` pixels at `scale`, as of a develop revision.
struct Shapes {
    revision: u64,
    frame: (u32, u32),
    scale: f64,
    shapes: Rc<[SpotShape]>,
    strokes: Strokes,
}

impl Default for State {
    fn default() -> Self {
        State {
            tab: HealTab::Spot,
            brush: Brush { mode: Mode::Heal, size: 0.02, feather: 50.0, opacity: 100.0 },
            eye_pet: false,
            eye_selected: None,
            eye_drag: None,
            message: None,
            selection: None,
            hover: None,
            gesture: None,
            paint: Vec::new(),
            grips: Vec::new(),
            focus: None,
            adds: 0,
            seen: RefCell::default(),
            shapes: None,
        }
    }
}

impl State {
    fn selected(&self, photo: Option<&str>, count: usize) -> Option<usize> {
        let (id, index) = self.selection.as_ref()?;
        (Some(id.as_str()) == photo && *index < count).then_some(*index)
    }

    fn select(&mut self, photo: Option<&str>, index: Option<usize>) {
        self.selection = photo.zip(index).map(|(p, i)| (p.to_string(), i));
    }

    fn pick(&mut self, photo: Option<&str>, index: usize, spot: Option<&Spot>) {
        self.select(photo, Some(index));
        if let Some(s) = spot {
            self.brush = Brush { mode: s.mode, size: s.size, feather: s.feather, opacity: s.opacity };
        }
    }
}

fn current(app: &FilmlabApp, cx: &App) -> (Option<String>, Rc<[Spot]>) {
    let d = app.develop.read(cx);
    let mut seen = app.tools.heal.seen.borrow_mut();
    let spots = match seen.as_ref().filter(|s| s.revision == d.revision) {
        Some(s) => s.spots.clone(),
        None => seen.insert(Seen { revision: d.revision, spots: spots::spots_of(d.settings.as_ref()).into() }).spots.clone(),
    };
    (d.photo_id.clone(), spots)
}
