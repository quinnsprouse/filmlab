use gpui_kit::*;

use crate::develop::Develop;
use crate::library::Library;
use crate::snapshots::SnapshotStore;

struct Unsaved {
    develop: WeakEntity<Develop>,
    library: WeakEntity<Library>,
    snapshots: WeakEntity<SnapshotStore>,
}

impl Global for Unsaved {}

pub fn install(develop: &Entity<Develop>, library: &Entity<Library>, snapshots: &Entity<SnapshotStore>, window: &Window, cx: &mut App) {
    cx.set_global(Unsaved { develop: develop.downgrade(), library: library.downgrade(), snapshots: snapshots.downgrade() });
    window.on_window_should_close(cx, |_, cx| {
        save(cx);
        true
    });
    cx.on_app_quit(|cx| {
        save(cx);
        async {}
    })
    .detach();
}

pub fn save(cx: &mut App) {
    crate::depth::cancel_active();
    crate::semantics::sam3::abort_inflight();
    crate::semantics::sam3::shutdown_worker();
    crate::preferences::flush_now();
    let Some(unsaved) = cx.try_global::<Unsaved>() else { return };
    let (develop, library, snapshots) = (unsaved.develop.upgrade(), unsaved.library.upgrade(), unsaved.snapshots.upgrade());
    if let Some(develop) = develop {
        develop.update(cx, |d, cx| d.flush(cx));
    }
    if let Some(library) = library {
        library.update(cx, |l, _| l.save_now());
    }
    if let Some(snapshots) = snapshots {
        snapshots.read(cx).flush_now();
    }
    crate::files::flush_writes();
}

pub fn quit(cx: &mut App) {
    save(cx);
    cx.quit();
}
