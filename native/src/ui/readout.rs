use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::*;

use super::theme;
use crate::develop::Develop;

const TEXT_SIZE: f32 = 11.;

/// The colour under the pointer on the open photo, a view of its own so a moving pointer redraws only this line and
/// never notifies the editor's observers.
pub struct CursorReadout {
    develop: Entity<Develop>,
    rgb: Option<[u8; 3]>,
    photo: Option<String>,
    renders: u64,
}

impl CursorReadout {
    pub fn new(develop: Entity<Develop>) -> CursorReadout {
        CursorReadout { develop, rgb: None, photo: None, renders: 0 }
    }

    /// The colour last pointed at, while it is on the open photo.
    pub fn rgb(&self) -> Option<[u8; 3]> {
        self.rgb
    }

    /// How many times this line has been drawn anew.
    pub fn renders(&self) -> u64 {
        self.renders
    }

    pub fn point_at(&mut self, uv: Option<(f64, f64)>, cx: &mut Context<CursorReadout>) {
        let develop = self.develop.read(cx);
        let rgb = develop.rgb_at(uv, cx);
        if rgb == self.rgb && (rgb.is_none() || develop.photo_id == self.photo) {
            return;
        }
        self.photo.clone_from(&develop.photo_id);
        self.rgb = rgb;
        cx.notify();
    }
}

fn exif_summary(facts: &serde_json::Value) -> String {
    let meta = &facts["meta"];
    let mut parts = Vec::new();
    if let Some(f) = meta["focal_mm"].as_f64() {
        parts.push(format!("{}mm", (f * 10.0).round() / 10.0));
    }
    if let Some(a) = meta["aperture"].as_f64() {
        parts.push(format!("ƒ/{a}"));
    }
    if let Some(s) = meta["shutter"].as_str().filter(|s| !s.is_empty()) {
        parts.push(if s.ends_with('s') { s.to_string() } else { format!("{s}s") });
    }
    if let Some(iso) = meta["iso"].as_f64() {
        parts.push(format!("ISO {}", iso.round() as u64));
    }
    parts.join(" · ")
}

impl Render for CursorReadout {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let develop = self.develop.read(cx);
        let shown = self.rgb.filter(|_| develop.photo_id == self.photo);
        if let Some([r, g, b]) = shown {
            return div()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .text_size(px(TEXT_SIZE))
                .font_features(theme::tabular())
                .child(div().text_color(hsla(0.01, 0.85, 0.65, 1.0)).child(format!("R {r}")))
                .child(div().text_color(hsla(0.35, 0.65, 0.62, 1.0)).child(format!("G {g}")))
                .child(div().text_color(hsla(0.60, 0.85, 0.68, 1.0)).child(format!("B {b}")));
        }
        let text = develop.facts.as_ref().map(exif_summary).unwrap_or_default();
        div()
            .w_full()
            .text_center()
            .text_size(px(TEXT_SIZE))
            .font_features(theme::tabular())
            .text_color(theme::tertiary())
            .truncate()
            .child(if text.is_empty() { " ".to_string() } else { text })
    }
}

#[derive(Clone, Copy)]
struct Placed {
    bounds: Bounds<Pixels>,
    mask: ContentMask<Pixels>,
}

/// The line the inspector keeps for the readout. The editor only reserves it and says where it landed; the window
/// draws the readout there itself, outside the editor's view, so a moving pointer never rebuilds the editor.
#[derive(Clone, Default)]
pub struct ReadoutSlot(Rc<Cell<Option<Placed>>>);

impl ReadoutSlot {
    /// Forgets where the line was, until the inspector reserves it again.
    pub fn vacate(&self) {
        self.0.set(None);
    }

    /// Where the readout is drawn in the window, while the inspector shows its line.
    pub fn bounds(&self) -> Option<Bounds<Pixels>> {
        self.0.get().map(|p| p.bounds)
    }

    /// An empty line the height of the readout's, which records where it is laid out and how it is clipped.
    pub fn reserve(&self) -> impl IntoElement {
        let slot = self.0.clone();
        let record = canvas(move |bounds, window, _| slot.set(Some(Placed { bounds, mask: window.content_mask() })), |_, _, _, _| {});
        div().relative().w_full().text_size(px(TEXT_SIZE)).child(" ").child(record.absolute().size_full())
    }

    /// Draws `readout` over the reserved line, clipped as the line is.
    pub fn overlay(&self, readout: Entity<CursorReadout>) -> ReadoutOverlay {
        ReadoutOverlay { slot: self.clone(), readout }
    }
}

/// The readout laid over the line the inspector reserved, placed when it is prepainted so it lands where the inspector
/// was laid out this same frame.
pub struct ReadoutOverlay {
    slot: ReadoutSlot,
    readout: Entity<CursorReadout>,
}

impl IntoElement for ReadoutOverlay {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for ReadoutOverlay {
    type RequestLayoutState = ();
    type PrepaintState = Option<(ContentMask<Pixels>, AnyElement)>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _id: Option<&GlobalElementId>, _inspector_id: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let style = Style { position: Position::Absolute, ..Style::default() };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let placed = self.slot.0.get()?;
        let mut line = div().size_full().flex().flex_col().justify_center().font_family(theme::FONT).child(self.readout.clone()).into_any_element();
        window.with_content_mask(Some(placed.mask), |window| line.prepaint_as_root(placed.bounds.origin, placed.bounds.size.into(), window, cx));
        Some((placed.mask, line))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        line: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some((mask, line)) = line {
            window.with_content_mask(Some(*mask), |window| line.paint(window, cx));
        }
    }
}
