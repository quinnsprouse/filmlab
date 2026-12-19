use filmlab::assets::{Assets, fonts};
use filmlab::gpu::{Gpu, Runner};
use filmlab::preferences;
use filmlab::ui::app::{FilmlabApp, bind, enqueue_open_urls};
use filmlab::ui::readout::{CursorReadout, ReadoutSlot};
use filmlab::ui::theme;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

// why: the system allocator keeps freed multi-megabyte blocks (every film frame's buffers) cached for good, so the
// app's footprint only ever grew; mimalloc returns them to the system
#[cfg(not(any(feature = "profile", feature = "dhat")))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "profile", not(feature = "dhat")))]
#[global_allocator]
static ALLOCATOR: tracy_client::ProfiledAllocator<mimalloc::MiMalloc> = tracy_client::ProfiledAllocator::new(mimalloc::MiMalloc, 0);

#[cfg(feature = "dhat")]
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

// why: mimalloc tags its pages 100 by default, the tag `footprint`, vmmap and Instruments name "IOAccelerator", so the
// heap read as GPU memory; tag 240 (VM_MEMORY_APPLICATION_SPECIFIC_1) shows it as the app's own. A page keeps the tag
// it was mapped with, and Rust's runtime allocates before main, so the tag is set by an initializer that runs first
const HEAP_TAG: std::ffi::c_long = 240;
// why: libmimalloc-sys 0.1.49 does not re-export these mimalloc v3 enum variants from mimalloc.h
const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;
const MI_OPTION_ARENA_PURGE_MULT: libmimalloc_sys::mi_option_t = 24;

#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static TAG_HEAP: extern "C" fn() = tag_heap;

extern "C" fn tag_heap() {
    unsafe {
        libmimalloc_sys::mi_option_set(libmimalloc_sys::mi_option_os_tag, HEAP_TAG);
        libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, 20);
        libmimalloc_sys::mi_option_set(MI_OPTION_ARENA_PURGE_MULT, 2);
    }
}

/// The window's content: the editor, cached so it is rebuilt only when it or what it observes changes, and the
/// pointer's colour readout drawn over the line the inspector reserves for it, so a moving pointer redraws that line
/// alone.
struct WindowRoot {
    app: Entity<FilmlabApp>,
    readout: Entity<CursorReadout>,
    slot: ReadoutSlot,
}

impl WindowRoot {
    fn new(app: Entity<FilmlabApp>, cx: &App) -> WindowRoot {
        let editor = app.read(cx);
        let (readout, slot) = (editor.cursor.clone(), editor.readout_slot.clone());
        WindowRoot { app, readout, slot }
    }
}

impl Render for WindowRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        filmlab::profile::ui_frame();
        div().size_full().relative().child(self.app.clone().cached(StyleRefinement::default().size_full())).child(self.slot.overlay(self.readout.clone()))
    }
}

fn restored_window_bounds(e2e: bool, cx: &mut App) -> WindowBounds {
    if e2e {
        // why: macOS stops presenting a window that's fully covered, and a scripted run opens behind the user's own
        // (centred) Filmlab window, so it sits at the top left where it's never wholly hidden
        return WindowBounds::Windowed(Bounds::new(point(px(0.), px(0.)), size(px(1480.), px(940.))));
    }
    if let Some(saved) = preferences::session().window {
        let width = saved.width.max(900.0);
        let height = saved.height.max(600.0);
        let candidate = Bounds::new(point(px(saved.x), px(saved.y)), size(px(width), px(height)));
        let visible = cx.displays().into_iter().any(|d| {
            let b = d.bounds();
            let inter = b.intersect(&candidate);
            f32::from(inter.size.width) >= 120.0 && f32::from(inter.size.height) >= 80.0
        });
        if visible {
            return if saved.maximized { WindowBounds::Maximized(candidate) } else { WindowBounds::Windowed(candidate) };
        }
    }
    WindowBounds::Windowed(Bounds::centered(None, size(px(1480.), px(940.)), cx))
}

fn open_gpu() -> Option<std::sync::Arc<Gpu>> {
    let cpu_forced = std::env::var_os("FILMLAB_CPU").is_some();
    let on_gpu = !cpu_forced && !preferences::config().use_cpu_renderer;
    filmlab_engine::set_gpu_enabled(on_gpu);
    let gpu = Gpu::open();
    if let Some(gpu) = &gpu {
        filmlab::gpu::share(gpu);
        // why: FILMLAB_CPU=1 keeps the film stage on the CPU, to compare against the GPU path
        if on_gpu {
            gpu.warm_darkroom();
        }
        filmlab_engine::install_gpu(Box::new(Runner(gpu.clone())));
    }
    gpu
}

fn main() {
    if std::env::var_os("FILMLAB_DEPTH_WORKER").is_some() {
        std::process::exit(filmlab::depth::run_worker());
    }
    if std::env::var_os("FILMLAB_SAM3_WORKER").is_some() {
        std::process::exit(filmlab::semantics::sam3::run_worker());
    }
    let cfg = preferences::config();
    filmlab::stocks::set_custom_folder(cfg.filmvision_dir.clone());
    theme::set_backdrop(cfg.backdrop);
    filmlab::profile::start();
    let opening_gpu = std::thread::Builder::new().name("filmlab-gpu-open".into()).spawn(open_gpu).expect("a thread to open the GPU");
    filmlab::perf::init();
    filmlab::cache::install_field_store();
    filmlab::develop::predecode_last_session();
    filmlab::cache::preload_last_frame();
    // why: scripted runs (the end-to-end test, MCP test launches with FILMLAB_BACKGROUND=1) leave the user's focus alone
    let e2e = ["FILMLAB_E2E", "FILMLAB_BACKGROUND"].iter().any(|k| std::env::var_os(k).is_some());
    let app = gpui_kit::application().with_assets(Assets);
    app.on_open_urls(enqueue_open_urls);
    app.run(move |cx| {
        gpui_kit::init(cx);
        let _ = cx.text_system().add_fonts(fonts());
        let system_dark = matches!(cx.window_appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark);
        let light = theme::resolve_light(cfg.appearance, system_dark);
        theme::set_light_chrome(light);
        Theme::change(if light { ThemeMode::Light } else { ThemeMode::Dark }, None, cx);
        let theme_now = Theme::global_mut(cx);
        theme_now.tokens.background = transparent_black().into();
        theme_now.font_family = theme::FONT.into();
        bind(cx);
        let options = WindowOptions {
            window_bounds: Some(restored_window_bounds(e2e, cx)),
            titlebar: Some(TitlebarOptions { title: Some("Filmlab".into()), appears_transparent: true, traffic_light_position: Some(point(px(18.), px(26.))) }),
            window_background: WindowBackgroundAppearance::Transparent,
            window_min_size: Some(size(px(900.), px(600.))),
            focus: !e2e,
            ..Default::default()
        };
        let mut opening_gpu = Some(opening_gpu);
        let mut editor = None;
        let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
            let gpu = opening_gpu.take().and_then(|opening| opening.join().ok()).flatten();
            let app = cx.new(|cx| FilmlabApp::new(gpu, window, cx));
            editor = Some(app.clone());
            cx.new(|cx| WindowRoot::new(app, cx))
        })
        .expect("window");
        let app = editor.expect("the window holds the editor");
        filmlab::profile::on_quit(cx);
        filmlab::ui::e2e::start(&app, window, cx);
        filmlab::mcp::start(&app, window, cx);
        if !e2e {
            cx.activate(true);
        }
    });
}
