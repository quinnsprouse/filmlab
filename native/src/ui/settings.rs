use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::*;

use super::app::FilmlabApp;
use super::controls::{Segmented, Toggle, header};
use super::theme;
use crate::mcp::ServerState;
use crate::preferences::{self, Appearance, Backdrop};
use crate::{cache, stocks};

struct SettingsWindowHandle {
    handle: Option<AnyWindowHandle>,
}

impl Global for SettingsWindowHandle {}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn open(app: &Entity<FilmlabApp>, main_window: AnyWindowHandle, cx: &mut App) {
    if let Some(existing) = cx.try_global::<SettingsWindowHandle>().and_then(|g| g.handle)
        && existing.update(cx, |_, window, _| window.activate_window()).is_ok()
    {
        return;
    }
    let app_weak = app.downgrade();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(540.), px(560.)), cx))),
        titlebar: Some(TitlebarOptions { title: Some("Settings".into()), appears_transparent: false, traffic_light_position: None }),
        window_min_size: Some(size(px(460.), px(460.))),
        focus: true,
        ..Default::default()
    };
    if let Ok((handle, _)) = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| SettingsView::new(app_weak, main_window, window, cx))
    }) {
        cx.set_global(SettingsWindowHandle { handle: Some(handle) });
    }
}

pub struct SettingsView {
    app: WeakEntity<FilmlabApp>,
    main_window: AnyWindowHandle,
    port_input: Entity<InputState>,
    _port_sub: Subscription,
    cache_bytes: Option<u64>,
    copied_notice: bool,
    focus: FocusHandle,
}

impl SettingsView {
    fn new(app: WeakEntity<FilmlabApp>, main_window: AnyWindowHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cfg = preferences::config();
        let port_input = cx.new(|cx| InputState::new(window, cx).default_value(cfg.mcp_port.to_string()).placeholder("47428"));
        let port_sub = cx.subscribe_in(&port_input, window, |view, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                view.apply_port(cx);
            }
        });
        let focus = cx.focus_handle();
        let mut view = SettingsView {
            app,
            main_window,
            port_input,
            _port_sub: port_sub,
            cache_bytes: None,
            copied_notice: false,
            focus,
        };
        view.refresh_cache_size(cx);
        view
    }

    fn refresh_cache_size(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let bytes = cx.background_spawn(async move { cache::size_bytes() }).await;
            let _ = this.update(cx, |view, cx| {
                view.cache_bytes = Some(bytes);
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_appearance(&self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.main_window.update(cx, |_, main_win, cx| {
            let _ = self.app.update(cx, |app, cx| app.apply_appearance(main_win, cx));
        });
        let cfg = preferences::config();
        let system_dark = matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark);
        let light = theme::resolve_light(cfg.appearance, system_dark);
        theme::set_light_chrome(light);
        theme::set_backdrop(cfg.backdrop);
        cx.notify();
    }

    fn apply_port(&mut self, cx: &mut Context<Self>) {
        let raw = self.port_input.read(cx).value().trim().to_string();
        let Ok(port) = raw.parse::<u16>() else { return };
        if port < 1024 {
            return;
        }
        preferences::update_config(|c| c.mcp_port = port);
        let enabled = preferences::config().mcp_enabled;
        crate::mcp::reconfigure(enabled, port, cx);
        cx.notify();
    }

    fn choose_lut_folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose Film LUT Folder".into()),
        });
        let app = self.app.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(dir) = paths.into_iter().next()
            {
                preferences::update_config(|c| c.filmvision_dir = Some(dir.clone()));
                stocks::set_custom_folder(Some(dir));
                let _ = app.update(cx, |app, cx| {
                    app.rescan_stocks(cx);
                    app.library.update(cx, |l, cx| l.reload_luts(cx));
                    app.develop.update(cx, |d, cx| d.reload_luts(cx));
                });
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
    }

    fn reset_lut_folder(&mut self, cx: &mut Context<Self>) {
        preferences::update_config(|c| c.filmvision_dir = None);
        stocks::set_custom_folder(None);
        let _ = self.app.update(cx, |app, cx| {
            app.rescan_stocks(cx);
            app.library.update(cx, |l, cx| l.reload_luts(cx));
            app.develop.update(cx, |d, cx| d.reload_luts(cx));
        });
        cx.notify();
    }

    fn clear_cache(&mut self, cx: &mut Context<Self>) {
        cache::clear_all();
        crate::semantics::vision::forget_instances();
        self.cache_bytes = Some(0);
        let _ = self.app.update(cx, |app, cx| {
            app.library.update(cx, |l, cx| l.invalidate_all_thumbnails(cx));
            app.show_hud("Cleared disk cache", None, cx);
        });
        cx.notify();
    }

    fn copy_mcp_config(&mut self, cx: &mut Context<Self>) {
        let port = crate::mcp::port();
        let snippet = serde_json::json!({
            "mcpServers": {
                "filmlab": {
                    "type": "http",
                    "url": crate::mcp::url(port)
                }
            }
        })
        .to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(snippet));
        self.copied_notice = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_secs(2)).await;
            let _ = this.update(cx, |view, cx| {
                view.copied_notice = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

fn small_btn(id: &'static str, label: impl Into<SharedString>, on_click: impl Fn(&mut Window, &mut App) + 'static) -> impl IntoElement {
    div()
        .id(id)
        .h(px(28.))
        .px(px(10.))
        .rounded(px(theme::RADIUS))
        .bg(theme::surface())
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::primary()))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::label())
        .on_click(move |_, window, cx| on_click(window, cx))
        .child(label.into())
}

fn card(title: &'static str, children: Vec<AnyElement>) -> AnyElement {
    div()
        .p(px(14.))
        .rounded(px(12.))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::outline())
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(header(title))
        .children(children)
        .into_any_element()
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cfg = preferences::config();
        let me = cx.entity();
        let appearances = [Appearance::System, Appearance::Dark, Appearance::Light];
        let backdrops = [Backdrop::Black, Backdrop::Dark, Backdrop::Gray, Backdrop::White];
        let stock_count = self.app.read_with(cx, |a, _| a.stocks.len()).unwrap_or(0);
        let lut_dir = stocks::folder().display().to_string();
        let mcp_state = crate::mcp::server_state();
        let (mcp_status_text, mcp_ok) = match &mcp_state {
            ServerState::Disabled => ("Disabled".to_string(), false),
            ServerState::Starting(p) => (format!("Starting on 127.0.0.1:{p}…"), false),
            ServerState::Listening(p) => (format!("Listening on 127.0.0.1:{p}"), true),
            ServerState::Error(e) => (format!("Error: {e}"), false),
        };
        let cache_text = self.cache_bytes.map(format_bytes).unwrap_or_else(|| "Calculating…".into());
        let sam_ok = crate::semantics::sam3::available();
        let depth_ok = crate::depth::available();

        let (me_app, me_bg, me_reopen, me_lut_pick, me_lut_reset) = (me.clone(), me.clone(), me.clone(), me.clone(), me.clone());
        let (me_mcp, me_port, me_copy, me_cpu, me_cache) = (me.clone(), me.clone(), me.clone(), me.clone(), me.clone());
        let app_weak_cpu = self.app.clone();

        let general = card(
            "General",
            vec![
                Segmented::new(
                    "set-appearance",
                    appearances.iter().map(|a| (SharedString::from(a.label()), *a == cfg.appearance)).collect(),
                    move |i, window, cx| {
                        let a = appearances[i];
                        preferences::update_config(|c| c.appearance = a);
                        me_app.update(cx, |v, cx| v.sync_appearance(window, cx));
                    },
                )
                .label("Appearance")
                .into_any_element(),
                Segmented::new(
                    "set-backdrop",
                    backdrops.iter().map(|b| (SharedString::from(b.label()), *b == cfg.backdrop)).collect(),
                    move |i, window, cx| {
                        let b = backdrops[i];
                        preferences::update_config(|c| c.backdrop = b);
                        me_bg.update(cx, |v, cx| v.sync_appearance(window, cx));
                    },
                )
                .label("Photo backdrop")
                .into_any_element(),
                Toggle::new("set-reopen", "Reopen last folder on launch", cfg.reopen_last_folder, move |on, _, cx| {
                    preferences::update_config(|c| c.reopen_last_folder = on);
                    me_reopen.update(cx, |_, cx| cx.notify());
                })
                .into_any_element(),
            ],
        );

        let film = card(
            "Film & LUTs",
            vec![
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(px(12.)).text_color(theme::primary()).truncate().child(lut_dir))
                    .child(div().text_size(px(11.)).text_color(theme::tertiary()).child(format!("{stock_count} stocks found")))
                    .into_any_element(),
                div()
                    .flex()
                    .gap(px(6.))
                    .child(small_btn("lut-choose", "Choose folder…", move |_, cx| {
                        me_lut_pick.update(cx, SettingsView::choose_lut_folder);
                    }))
                    .child(small_btn("lut-reset", "Default", move |_, cx| {
                        me_lut_reset.update(cx, SettingsView::reset_lut_folder);
                    }))
                    .child(small_btn("lut-reveal", "Show in Finder", move |_, cx| {
                        cx.reveal_path(&stocks::folder());
                    }))
                    .into_any_element(),
            ],
        );

        let agent = card(
            "Agent (MCP)",
            vec![
                Toggle::new("set-mcp-on", "Enable local MCP server", cfg.mcp_enabled, move |on, _, cx| {
                    preferences::update_config(|c| c.mcp_enabled = on);
                    let port = preferences::config().mcp_port;
                    crate::mcp::reconfigure(on, port, cx);
                    me_mcp.update(cx, |_, cx| cx.notify());
                })
                .into_any_element(),
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(div().text_size(px(12.)).text_color(theme::label()).child("Port"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .w(px(88.))
                                    .h(px(28.))
                                    .px(px(8.))
                                    .rounded(px(theme::RADIUS))
                                    .bg(theme::fill())
                                    .flex()
                                    .items_center()
                                    .child(Input::new(&self.port_input).appearance(false).bordered(false).focus_bordered(false).text_color(theme::primary())),
                            )
                            .child(small_btn("mcp-apply", "Apply", move |_, cx| {
                                me_port.update(cx, SettingsView::apply_port);
                            })),
                    )
                    .into_any_element(),
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().size(px(7.)).rounded_full().bg(if mcp_ok { hsla(0.36, 0.7, 0.48, 1.0) } else { theme::tertiary() }))
                            .child(div().text_size(px(11.)).text_color(theme::secondary()).child(mcp_status_text)),
                    )
                    .child(small_btn("mcp-copy", if self.copied_notice { "Copied" } else { "Copy config" }, move |_, cx| {
                        me_copy.update(cx, SettingsView::copy_mcp_config);
                    }))
                    .into_any_element(),
            ],
        );

        let perf = card(
            "Models & Performance",
            vec![
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(12.))
                    .child(div().text_color(theme::label()).child("SAM 3 & Depth models"))
                    .child(
                        div()
                            .text_color(theme::tertiary())
                            .child(format!("SAM 3: {} · Depth: {}", if sam_ok { "Ready" } else { "Not installed" }, if depth_ok { "Ready" } else { "Not installed" })),
                    )
                    .into_any_element(),
                Toggle::new("set-cpu", "Use CPU film renderer", cfg.use_cpu_renderer, move |on, _, cx| {
                    preferences::update_config(|c| c.use_cpu_renderer = on);
                    if std::env::var_os("FILMLAB_CPU").is_none() {
                        filmlab_engine::set_gpu_enabled(!on);
                    }
                    let _ = app_weak_cpu.update(cx, |app, cx| {
                        app.develop.update(cx, |d, cx| d.invalidate_renders(cx));
                    });
                    me_cpu.update(cx, |_, cx| cx.notify());
                })
                .into_any_element(),
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().text_size(px(12.)).text_color(theme::label()).child("Disk cache"))
                            .child(div().text_size(px(11.)).font_features(theme::tabular()).text_color(theme::tertiary()).child(cache_text)),
                    )
                    .child(small_btn("cache-clear", "Clear cache", move |_, cx| {
                        me_cache.update(cx, SettingsView::clear_cache);
                    }))
                    .into_any_element(),
            ],
        );

        div()
            .id("settings-root")
            .size_full()
            .track_focus(&self.focus)
            .bg(theme::backdrop())
            .font_family(theme::FONT)
            .text_color(theme::primary())
            .overflow_y_scroll()
            .p(px(18.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .on_key_down(|event: &KeyDownEvent, window, _| {
                if event.keystroke.key == "escape" || (event.keystroke.modifiers.platform && event.keystroke.key == "w") {
                    window.remove_window();
                }
            })
            .child(general)
            .child(film)
            .child(agent)
            .child(perf)
    }
}
