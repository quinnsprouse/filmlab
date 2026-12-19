use std::cell::Cell;

use block2::RcBlock;
use futures::channel::{mpsc, oneshot};
use gpui_kit::{Bounds, Pixels, Point, Window};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSControlStateValueOff, NSControlStateValueOn, NSMenu, NSMenuDelegate, NSMenuItem, NSView};
use objc2_foundation::{NSOperationQueue, NSPoint, NSString};

use crate::glass::renderer_view;

/// A menu opened with [`popup_previewing`] reports each item the pointer or arrow keys highlight, then ends with
/// `Closed` and the item picked, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuEvent {
    Highlighted(Option<usize>),
    Closed(Option<usize>),
}

pub struct Ivars {
    picked: Cell<isize>,
    highlights: Option<mpsc::UnboundedSender<MenuEvent>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    unsafe impl NSMenuDelegate for Target {
        #[unsafe(method(menu:willHighlightItem:))]
        fn will_highlight(&self, _menu: &NSMenu, item: Option<&NSMenuItem>) {
            if let Some(highlights) = &self.ivars().highlights {
                let _ = highlights.unbounded_send(MenuEvent::Highlighted(item.and_then(pickable_tag)));
            }
        }
    }

    impl Target {
        #[unsafe(method(pick:))]
        fn pick(&self, sender: &NSMenuItem) {
            self.ivars().picked.set(sender.tag());
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker, highlights: Option<mpsc::UnboundedSender<MenuEvent>>) -> Retained<Target> {
        let this = Target::alloc(mtm).set_ivars(Ivars { picked: Cell::new(-1), highlights });
        unsafe { msg_send![super(this), init] }
    }
}

fn pickable_tag(item: &NSMenuItem) -> Option<usize> {
    let picks = item.action() == Some(sel!(pick:));
    picks.then(|| usize::try_from(item.tag()).ok()).flatten()
}

#[derive(Clone)]
pub enum Entry {
    Item { label: String, checked: bool },
    Tagged { label: String, checked: bool, tag: usize },
    Submenu { label: String, items: Vec<Entry> },
    Header(String),
    Separator,
}

// why: AppKit's own menus look and behave natively (Liquid Glass on macOS 26), but tracking runs a nested
// run loop, so the menu opens from the main queue after GPUI's event handling has returned
pub fn popup(window: &Window, anchor: Bounds<Pixels>, entries: Vec<Entry>) -> oneshot::Receiver<Option<usize>> {
    let x = f64::from(f32::from(anchor.left()));
    let bottom = f64::from(f32::from(anchor.bottom()));
    popup_point(window, x, bottom, entries)
}

pub fn popup_at(window: &Window, at: Point<Pixels>, entries: Vec<Entry>) -> oneshot::Receiver<Option<usize>> {
    let x = f64::from(f32::from(at.x));
    let y = f64::from(f32::from(at.y));
    popup_point(window, x, y, entries)
}

pub fn popup_previewing(window: &Window, anchor: Bounds<Pixels>, entries: Vec<Entry>) -> mpsc::UnboundedReceiver<MenuEvent> {
    let (highlights, events) = mpsc::unbounded();
    let closed = highlights.clone();
    let x = f64::from(f32::from(anchor.left()));
    let bottom = f64::from(f32::from(anchor.bottom()));
    open(window, x, bottom, entries, Some(highlights), move |picked| {
        let _ = closed.unbounded_send(MenuEvent::Closed(picked));
    });
    events
}

fn popup_point(window: &Window, x: f64, bottom: f64, entries: Vec<Entry>) -> oneshot::Receiver<Option<usize>> {
    let (tx, rx) = oneshot::channel();
    open(window, x, bottom, entries, None, move |picked| {
        let _ = tx.send(picked);
    });
    rx
}

fn open(window: &Window, x: f64, bottom: f64, entries: Vec<Entry>, highlights: Option<mpsc::UnboundedSender<MenuEvent>>, report: impl FnOnce(Option<usize>) + 'static) {
    let Some(view) = renderer_view(window) else {
        report(None);
        return;
    };
    let report = Cell::new(Some(report));
    let pending = Cell::new(Some((entries, highlights)));
    let block = RcBlock::new(move || {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let (Some(report), Some((entries, highlights))) = (report.take(), pending.take()) else { return };
        report(show(mtm, &view, x, bottom, entries, highlights));
    });
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&block) };
}

fn populate(mtm: MainThreadMarker, menu: &NSMenu, target: &Target, entries: &[Entry], next_index: &mut isize) -> Option<Retained<NSMenuItem>> {
    let mut checked = None;
    for entry in entries {
        match entry {
            Entry::Separator => menu.addItem(&NSMenuItem::separatorItem(mtm)),
            Entry::Header(title) => {
                let item = NSMenuItem::sectionHeaderWithTitle(&NSString::from_str(title), mtm);
                menu.addItem(&item);
            }
            Entry::Item { label, checked: on } => {
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(label),
                        Some(sel!(pick:)),
                        &NSString::from_str(""),
                    )
                };
                unsafe { item.setTarget(Some(as_object(target))) };
                item.setTag(*next_index);
                item.setState(if *on { NSControlStateValueOn } else { NSControlStateValueOff });
                if *on {
                    checked = Some(item.clone());
                }
                menu.addItem(&item);
                *next_index += 1;
            }
            Entry::Tagged { label, checked: on, tag } => {
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(label),
                        Some(sel!(pick:)),
                        &NSString::from_str(""),
                    )
                };
                unsafe { item.setTarget(Some(as_object(target))) };
                item.setTag(*tag as isize);
                item.setState(if *on { NSControlStateValueOn } else { NSControlStateValueOff });
                if *on {
                    checked = Some(item.clone());
                }
                menu.addItem(&item);
            }
            Entry::Submenu { label, items } => {
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(label),
                        None,
                        &NSString::from_str(""),
                    )
                };
                let sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(label));
                sub.setAutoenablesItems(false);
                sub.setDelegate(Some(ProtocolObject::from_ref(target)));
                populate(mtm, &sub, target, items, next_index);
                item.setSubmenu(Some(&sub));
                menu.addItem(&item);
            }
        }
    }
    checked
}

fn show(mtm: MainThreadMarker, view: &NSView, x: f64, bottom: f64, entries: Vec<Entry>, highlights: Option<mpsc::UnboundedSender<MenuEvent>>) -> Option<usize> {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));
    menu.setAutoenablesItems(false);
    let target = Target::new(mtm, highlights);
    menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
    let mut index = 0isize;
    let checked = populate(mtm, &menu, &target, &entries, &mut index);
    let y = if view.isFlipped() { bottom } else { view.bounds().size.height - bottom };
    menu.popUpMenuPositioningItem_atLocation_inView(checked.as_deref(), NSPoint::new(x, y), Some(view));
    let picked = target.ivars().picked.get();
    (picked >= 0).then_some(picked as usize)
}

fn as_object(target: &Target) -> &AnyObject {
    let object: &NSObject = target;
    object
}
