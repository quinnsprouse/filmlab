use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::{Bounds, FocusHandle, Pixels, Subscription, Task};

use super::hover::Hover;
use super::model::{Mask, MaskOp, Pt};
use super::scene::{Grip, Scene};
use super::view::ViewSpace;
use crate::masks::segment::PortraitPart;
use crate::masks::visualize::MaskInspectView;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum OverlayMode {
    #[default]
    Off,
    Contour,
    Fill,
    Matte,
    OnBlack,
    OnWhite,
}

impl OverlayMode {
    pub const ALL: [OverlayMode; 6] =
        [OverlayMode::Off, OverlayMode::Contour, OverlayMode::Fill, OverlayMode::Matte, OverlayMode::OnBlack, OverlayMode::OnWhite];

    pub fn cycle(self) -> Self {
        let at = OverlayMode::ALL.iter().position(|m| *m == self).unwrap_or(0);
        OverlayMode::ALL[(at + 1) % OverlayMode::ALL.len()]
    }

    pub fn label(self) -> &'static str {
        match self {
            OverlayMode::Off => "Off",
            OverlayMode::Contour => "Contour",
            OverlayMode::Fill => "Fill",
            OverlayMode::Matte => "Matte",
            OverlayMode::OnBlack => "On Black",
            OverlayMode::OnWhite => "On White",
        }
    }

    pub fn inspect_view(self) -> Option<MaskInspectView> {
        match self {
            OverlayMode::Off => None,
            OverlayMode::Contour => Some(MaskInspectView::Contour),
            OverlayMode::Fill => Some(MaskInspectView::Rubylith),
            OverlayMode::Matte => Some(MaskInspectView::Matte),
            OverlayMode::OnBlack => Some(MaskInspectView::OnBlack),
            OverlayMode::OnWhite => Some(MaskInspectView::OnWhite),
        }
    }

    pub fn opacity(self) -> u8 {
        match self {
            OverlayMode::Off | OverlayMode::Contour => 0,
            OverlayMode::Fill => 45,
            OverlayMode::Matte | OverlayMode::OnBlack | OverlayMode::OnWhite => 100,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Interaction {
    #[default]
    Adjust,
    Paint(Option<u32>),
    Pick,
    PickDepth(u32, usize),
    Object(Option<(u32, usize)>),
    Describe,
}

pub struct DescribePrompt {
    pub draft: String,
    pub focus: FocusHandle,
    pub target: Option<(u32, MaskOp)>,
}

#[derive(Clone, Copy)]
pub struct BrushSettings {
    pub size: f64,
    pub feather: f64,
    pub flow: f64,
    pub erase: bool,
    pub auto_mask: bool,
}

impl Default for BrushSettings {
    fn default() -> Self {
        BrushSettings { size: 0.03, feather: 50.0, flow: 100.0, erase: false, auto_mask: false }
    }
}

pub enum Drag {
    Handle { grip: Grip, start: Pt },
    Paint { points: Vec<Pt> },
    ObjectBox { start: Pt, current: Pt },
}

pub struct Rename {
    pub id: u32,
    pub draft: String,
    pub fresh: bool,
    pub focus: FocusHandle,
    pub _blur: Subscription,
}

#[derive(Clone)]
pub struct PendingClicks {
    pub mid_comp: Option<(u32, usize)>,
    pub hint: Vec<Pt>,
    pub exclude: Vec<Pt>,
    pub box_rect: Option<[f32; 4]>,
    pub edge: f64,
}

pub struct ObjectCandidates {
    pub mask_id: u32,
    pub comp: usize,
    pub selected: usize,
    pub clicks: Vec<[f32; 3]>,
    pub items: Vec<(lightcraft_develop::SegMask, Vec<f32>)>,
}

#[derive(Default)]
pub struct Pointer {
    pub drag: Option<Drag>,
    pub cursor: Option<Pt>,
    pub alt: bool,
    pub over_grip: bool,
    pub scene: Scene,
    pub space: Option<ViewSpace>,
    pub masks: Rc<Vec<Mask>>,
    pub active: Option<u32>,
    pub frame: Bounds<Pixels>,
}

#[derive(Default)]
pub struct State {
    pub photo_id: Option<String>,
    pub active: Option<u32>,
    pub overlay_mode: OverlayMode,
    pub flash_mask: Option<u32>,
    pub flash_task: Option<Task<()>>,
    pub hovered: Option<u32>,
    pub engaged: bool,
    pub luma_map: bool,
    pub interaction: Interaction,
    pub brush: BrushSettings,
    pub error: Option<String>,
    pub open: HashMap<&'static str, bool>,
    pub rename: Option<Rename>,
    pub describe: Option<DescribePrompt>,
    pub object_op: Option<(u32, MaskOp)>,
    pub sam_busy: Option<String>,
    pub portrait_busy: Option<PortraitPart>,
    pub selected_person: Option<usize>,
    pub people: Option<(String, Option<usize>)>,
    pub sam_req: u64,
    pub sam_cancel: Arc<AtomicBool>,
    pub pending_clicks: Option<PendingClicks>,
    pub object_box: Option<[f32; 4]>,
    pub object_candidates: Option<ObjectCandidates>,
    pub pointer: Pointer,
    pub hover: Hover,
    pub focus: Option<FocusHandle>,
    pub seen: RefCell<Option<(u64, Rc<Vec<Mask>>)>>,
}

impl State {
    pub fn active_for(&self, photo_id: Option<&String>) -> Option<u32> {
        if self.photo_id.as_ref() == photo_id { self.active } else { None }
    }

    pub fn is_open(&self, id: &'static str, default: bool) -> bool {
        self.open.get(id).copied().unwrap_or(default)
    }

    pub fn next_sam_request(&mut self) -> (u64, Arc<AtomicBool>) {
        self.sam_cancel.store(true, Ordering::Release);
        crate::model_queue::wake_all();
        self.sam_req = self.sam_req.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.sam_cancel = cancel.clone();
        (self.sam_req, cancel)
    }

    pub fn reset_transient(&mut self) {
        self.sam_cancel.store(true, Ordering::Release);
        crate::model_queue::wake_all();
        self.sam_req = self.sam_req.wrapping_add(1);
        self.sam_cancel = Arc::default();
        self.sam_busy = None;
        self.portrait_busy = None;
        self.selected_person = None;
        self.people = None;
        self.pending_clicks = None;
        self.object_box = None;
        self.object_candidates = None;
        self.flash_mask = None;
        self.flash_task = None;
        self.describe = None;
        self.object_op = None;
        self.rename = None;
        self.error = None;
        self.hovered = None;
        self.engaged = false;
        self.interaction = Interaction::Adjust;
        self.pointer = Pointer::default();
        self.hover.forget_targets();
        *self.seen.borrow_mut() = None;
    }
}
