use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use filmlab_engine::core::{self, Facts, WbMode, WhiteBalanceView};
use filmlab_engine::develop::Treatment;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::app::FilmlabApp;
use super::color_rail::ColorRail;
use super::controls::{Picker, Placed, Segmented, Toggle, header};
use super::curve::{self, Tab};
use super::panel::{GRADING_REGIONS, MIXER_BANDS, PHYSICAL_SECTIONS, Row, SECTIONS, sentence};
use super::range::{RangeEnd, RangeSlider};
use super::slider::ParamSlider;
use super::wheels::{GradingWheels, Tint, Wheel};
use super::{icon, theme};
use crate::develop::{Develop, Dropper, Status};
use crate::film::{FilmSettings, GAUGES, Gauge, PhysicalFormat, PhysicalMode, PhysicalPaper, PhysicalRequest, PhysicalStock, Structure};
use crate::menu::{Entry, popup_at};
use crate::preferences;
use crate::settings::Settings;
use crate::stocks::{DEFAULT_NEGATIVE, DEFAULT_PRINT, Stock, StockKind};

#[derive(Deserialize, Clone)]
pub struct Spec {
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub step: f64,
    pub decimals: usize,
}

static SPECS: LazyLock<HashMap<String, Spec>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Raw {
        id: String,
        #[serde(flatten)]
        spec: Spec,
    }
    let raw: Vec<Raw> = core::controls().ok().and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
    raw.into_iter().map(|r| (r.id, r.spec)).collect()
});

pub fn spec(id: &str) -> Option<&'static Spec> {
    SPECS.get(id)
}

pub(super) fn format(spec: &Spec, value: f64) -> String {
    let text = format!("{value:.prec$}", prec = spec.decimals);
    if value > 0.0 && spec.min < 0.0 { format!("+{text}") } else { text }
}

/// The id an enum setting is saved as (`asShot`, `highlightPriority`).
fn saved_as(value: impl Serialize) -> String {
    serde_json::to_value(value).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

const WB_MODES: [(&str, &str); 9] = [
    ("asShot", "As shot"),
    ("auto", "Auto"),
    ("daylight", "Daylight"),
    ("cloudy", "Cloudy"),
    ("shade", "Shade"),
    ("tungsten", "Tungsten"),
    ("fluorescent", "Fluorescent"),
    ("flash", "Flash"),
    ("custom", "Custom"),
];

pub struct Ui {
    pub open: HashMap<&'static str, bool>,
    pub mixer: usize,
    pub point_color_index: usize,
    pub point_color_ranges: bool,
    pub grading: usize,
    pub curve: curve::State,
    pub placed: Placed,
    pub scroll: ScrollHandle,
    pub profiles_open: bool,
}

impl Default for Ui {
    fn default() -> Self {
        let mut open: HashMap<&'static str, bool> = SECTIONS.iter().map(|s| (s.id, s.open)).collect();
        for s in PHYSICAL_SECTIONS {
            open.entry(s.id).or_insert(s.open);
        }
        Ui {
            open,
            mixer: 0,
            point_color_index: 0,
            point_color_ranges: false,
            grading: 1,
            curve: curve::State::default(),
            placed: Placed::default(),
            scroll: ScrollHandle::new(),
            profiles_open: false,
        }
    }
}

const ROWS_ABOVE_SECTIONS: usize = 2;

impl Ui {
    pub fn reveal(&self, section: &str) {
        if let Some(index) = SECTIONS.iter().position(|s| s.id == section) {
            self.scroll.scroll_to_top_of_item(ROWS_ABOVE_SECTIONS + 2 * index);
        }
    }
}

type Rows = Vec<AnyElement>;

fn control(id: impl Into<String>, label: impl Into<String>, ctx: &Ctx, develop: &Entity<Develop>) -> Option<AnyElement> {
    slider(id, label, ctx, develop).map(IntoElement::into_any_element)
}

fn slider(id: impl Into<String>, label: impl Into<String>, ctx: &Ctx, develop: &Entity<Develop>) -> Option<ParamSlider> {
    let (id, label): (String, String) = (id.into(), label.into());
    let spec = spec(&id)?;
    let values = &ctx.values;
    let agent = ctx.marks.contains(&id);
    let d = develop.clone();
    let reset = spec.default;
    let value = values.get(&id).copied().unwrap_or(0.0);
    Some(
        ParamSlider::new(SharedString::from(id.clone()), label.clone(), value, spec.min, spec.max)
            .step(spec.step)
            .decimals(spec.decimals)
            .fallback(reset)
            .agent(agent)
            .when_some(ColorRail::for_control(&id, values), ParamSlider::rail)
            .when(is_angle(&id), |s| s.shown(format!("{value:.0}°")))
            .on_change(move |v, _, cx| {
                let text = format(spec, v);
                d.update(cx, |d, cx| d.edit_controls(&[(id.as_str(), v)], &format!("{label} {text}"), cx));
            }),
    )
}

fn is_angle(id: &str) -> bool {
    id.starts_with("grading.") && id.ends_with(".hue")
}

fn hue_range(low: &'static str, high: &'static str, label: &'static str, (from, to): (f64, f64), ctx: &Ctx, develop: &Entity<Develop>, placed: &Placed) -> Option<AnyElement> {
    let end = |id: &str| -> Option<RangeEnd> {
        let spec = spec(id)?;
        Some(RangeEnd { value: ctx.values.get(id).copied().unwrap_or(spec.default), min: spec.min, max: spec.max, fallback: spec.default })
    };
    let d = develop.clone();
    let range = RangeSlider::new(SharedString::from(low), label, end(low)?, end(high)?, ColorRail::Spectrum { from, to })
        .agent(ctx.marks.contains(low) || ctx.marks.contains(high))
        .on_change(move |lo, hi, _, cx| d.update(cx, |d, cx| d.edit_controls(&[(low, lo), (high, hi)], &format!("{label} {lo:.0}–{hi:.0}"), cx)));
    Some(div().relative().child(range).child(placed.record(low)).into_any_element())
}

fn grading_wheels(app: &FilmlabApp, ctx: &Ctx, develop: &Entity<Develop>, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let value = |region: &str, part: &str| ctx.values.get(&format!("grading.{region}.{part}")).copied().unwrap_or(0.0);
    let wheels = GRADING_REGIONS.iter().map(|region| Wheel { region, label: sentence(region).into(), tint: Tint { hue: value(region, "hue"), sat: value(region, "sat") } }).collect();
    let (me, d) = (cx.entity(), develop.clone());
    GradingWheels::new(
        wheels,
        app.ui.grading,
        app.ui.placed.clone(),
        move |i, _, cx| {
            me.update(cx, |app, cx| {
                app.ui.grading = i;
                cx.notify();
            })
        },
        move |i, tint, _, cx| {
            let region = GRADING_REGIONS[i];
            let (hue, sat) = (format!("grading.{region}.hue"), format!("grading.{region}.sat"));
            let label = if tint.sat.round() == 0.0 { format!("{} tint reset", sentence(region)) } else { format!("{} tint {:.0}° · {:.0}", sentence(region), tint.hue, tint.sat) };
            d.update(cx, |d, cx| d.edit_controls(&[(hue.as_str(), tint.hue), (sat.as_str(), tint.sat)], &label, cx));
        },
    )
    .into_any_element()
}

fn hint(text: impl Into<SharedString>) -> AnyElement {
    div().px(px(2.)).pb(px(4.)).text_size(px(12.)).line_height(px(18.)).text_color(theme::tertiary()).child(text.into()).into_any_element()
}

fn tone_curve(app: &FilmlabApp, ctx: &Ctx, develop: &Entity<Develop>, cx: &mut Context<FilmlabApp>) -> Rows {
    let shown = curve::Shown::of(app, &ctx.settings, &ctx.values, &ctx.marks, cx);
    let mut rows: Rows = vec![curve::tabs(app, &shown, cx), curve::graph(app, &shown, cx)];
    if shown.tab == Tab::Regions {
        for (id, label) in curve::REGIONS.iter().rev() {
            rows.extend(slider(*id, *label, ctx, develop).map(|s| s.lit(shown.lit_region() == Some(*id)).into_any_element()));
        }
    } else {
        rows.extend(shown.hint().map(hint));
        rows.push(curve::presets(&shown, cx));
    }
    rows.extend(control("curve.refineSaturation", "Refine saturation", ctx, develop));
    rows
}

const PHYSICAL_STOCKS: [(PhysicalStock, &str); 6] = [
    (PhysicalStock::Portra400, "Kodak Portra 400"),
    (PhysicalStock::Gold200, "Kodak Gold 200"),
    (PhysicalStock::Fuji400H, "Fuji Pro 400H"),
    (PhysicalStock::CineStill800T, "CineStill 800T"),
    (PhysicalStock::Ektachrome100, "Ektachrome E100"),
    (PhysicalStock::TriX400, "Kodak Tri-X 400"),
];

const PHYSICAL_MODES: [(PhysicalMode, &str); 3] = [
    (PhysicalMode::Ra4, "RA-4"),
    (PhysicalMode::Noritsu, "Noritsu"),
    (PhysicalMode::Frontier, "Frontier"),
];

const PHYSICAL_PAPERS: [(PhysicalPaper, &str); 5] = [
    (PhysicalPaper::Auto, "Auto"),
    (PhysicalPaper::Endura, "Kodak Endura"),
    (PhysicalPaper::Premier, "Endura Premier"),
    (PhysicalPaper::Crystal, "Crystal Archive"),
    (PhysicalPaper::Fiber, "Silver Fiber"),
];

const PHYSICAL_FORMATS: [(PhysicalFormat, &str); 3] = [
    (PhysicalFormat::Mm35, "35mm"),
    (PhysicalFormat::Mm6x7, "6×7"),
    (PhysicalFormat::Mm4x5, "4×5"),
];

fn with_physical(film: &FilmSettings, change: impl FnOnce(&mut PhysicalRequest)) -> FilmSettings {
    let mut next = film.clone();
    let mut pr = next.physical.unwrap_or_default();
    change(&mut pr);
    next.physical = Some(pr);
    next
}

fn edit_phys_action(develop: &Entity<Develop>, film: &FilmSettings, key: &'static str, label: String, change: impl Fn(&mut PhysicalRequest) + 'static) -> impl Fn(&mut App) + 'static {
    let next = with_physical(film, change);
    let d = develop.clone();
    move |cx: &mut App| d.update(cx, |d, cx| d.edit_film(next.clone(), &label, &format!("film.physical.{key}"), cx))
}

fn preview_film(develop: &Entity<Develop>, look: impl Fn(usize) -> FilmSettings + 'static) -> impl Fn(Option<usize>, &mut Window, &mut App) + 'static {
    let d = develop.clone();
    move |over, _, cx| d.update(cx, |d, cx| d.set_film_preview(over.map(&look), cx))
}

struct PhysSliderSpec {
    id: &'static str,
    label: &'static str,
    value: f64,
    min: f64,
    max: f64,
    step: f64,
    decimals: usize,
    reset: f64,
    rail: Option<ColorRail>,
}

fn phys_slider(spec: PhysSliderSpec, film: &FilmSettings, marks: &HashSet<String>, develop: &Entity<Develop>, apply: fn(&mut PhysicalRequest, f64)) -> AnyElement {
    let (d, f) = (develop.clone(), film.clone());
    let (id, label, decimals) = (spec.id, spec.label, spec.decimals);
    ParamSlider::new(id, label, spec.value, spec.min, spec.max)
        .step(spec.step)
        .decimals(decimals)
        .fallback(spec.reset)
        .when_some(spec.rail, ParamSlider::rail)
        .agent(marks.contains(&format!("film.physical.{id}")))
        .on_change(move |v, _, cx| {
            let mut next = f.clone();
            let mut pr = next.physical.unwrap_or_default();
            apply(&mut pr, v);
            next.physical = Some(pr);
            d.update(cx, |d, cx| d.edit_film(next, &format!("{label} {v:.decimals$}"), &format!("film.physical.{id}"), cx));
        })
        .into_any_element()
}

fn cmy_to_warmth_tint(cmy: [f32; 3]) -> (f64, f64) {
    let w = f64::from(cmy[0] - cmy[2]).clamp(-50.0, 50.0);
    let t = (0.5 * f64::from(cmy[0] + cmy[2]) - f64::from(cmy[1])).clamp(-50.0, 50.0);
    (w, t)
}

fn warmth_tint_to_cmy(w: f64, t: f64) -> [f32; 3] {
    [(0.5 * w + t / 3.0) as f32, (-2.0 * t / 3.0) as f32, (-0.5 * w + t / 3.0) as f32]
}

fn physical_rows(film: &FilmSettings, phys: PhysicalRequest, marks: &HashSet<String>, develop: &Entity<Develop>, cx: &mut Context<FilmlabApp>) -> Rows {
    let mut rows: Rows = Vec::new();
    let current_stock = PHYSICAL_STOCKS.iter().find(|(s, _)| *s == phys.stock).map(|(_, l)| *l).unwrap_or("Kodak Portra 400");
    let listed_stocks: Vec<(bool, String)> = PHYSICAL_STOCKS.iter().map(|(s, l)| (*s == phys.stock, (*l).to_string())).collect();
    let (d, f, previewed) = (develop.clone(), film.clone(), film.clone());
    rows.push(
        Picker::new(
            "phys-stock",
            "Stock",
            current_stock,
            move || listed_stocks.iter().map(|(c, l)| Entry::Item { label: l.clone(), checked: *c }).collect(),
            move |i, _, cx| {
                let (stock, name) = PHYSICAL_STOCKS[i];
                if stock != phys.stock {
                    let next = f.physical_for(Some(stock));
                    edit_phys_action(&d, &f, "stock", format!("Stock {name}"), move |p| *p = next)(cx);
                }
            },
        )
        .on_hover(preview_film(develop, move |i| with_physical(&previewed, |p| *p = previewed.physical_for(Some(PHYSICAL_STOCKS[i].0)))))
        .into_any_element(),
    );

    let (d, f) = (develop.clone(), film.clone());
    rows.push(
        Segmented::new(
            "phys-mode",
            PHYSICAL_MODES.iter().map(|(m, l)| (SharedString::from(*l), *m == phys.output_mode)).collect(),
            move |i, _, cx| {
                let (mode, name) = PHYSICAL_MODES[i];
                edit_phys_action(&d, &f, "outputMode", format!("Finish {name}"), move |p| p.output_mode = mode)(cx);
            },
        )
        .label("Finish")
        .into_any_element(),
    );

    if phys.output_mode == PhysicalMode::Ra4 && phys.stock != PhysicalStock::Ektachrome100 {
        let current_paper = PHYSICAL_PAPERS.iter().find(|(p, _)| *p == phys.paper).map(|(_, l)| *l).unwrap_or("Auto");
        let listed_papers: Vec<(bool, String)> = PHYSICAL_PAPERS.iter().map(|(p, l)| (*p == phys.paper, (*l).to_string())).collect();
        let (d, f, previewed) = (develop.clone(), film.clone(), film.clone());
        rows.push(
            Picker::new(
                "phys-paper",
                "Paper",
                current_paper,
                move || listed_papers.iter().map(|(c, l)| Entry::Item { label: l.clone(), checked: *c }).collect(),
                move |i, _, cx| {
                    let (paper, name) = PHYSICAL_PAPERS[i];
                    edit_phys_action(&d, &f, "paper", format!("Paper {name}"), move |p| p.paper = paper)(cx);
                },
            )
            .on_hover(preview_film(develop, move |i| with_physical(&previewed, |p| p.paper = PHYSICAL_PAPERS[i].0)))
            .into_any_element(),
        );
    }

    let (d, f) = (develop.clone(), film.clone());
    rows.push(
        Segmented::new(
            "phys-format",
            PHYSICAL_FORMATS.iter().map(|(fmt, l)| (SharedString::from(*l), *fmt == phys.format)).collect(),
            move |i, _, cx| {
                let (format, name) = PHYSICAL_FORMATS[i];
                edit_phys_action(&d, &f, "format", format!("Format {name}"), move |p| p.format = format)(cx);
            },
        )
        .label("Format")
        .into_any_element(),
    );

    rows.push(phys_slider(
        PhysSliderSpec { id: "depthSculpt", label: "3D Depth", value: (f64::from(phys.depth_sculpt) * 100.0).round(), min: 0.0, max: 100.0, step: 1.0, decimals: 0, reset: 100.0, rail: None },
        film,
        marks,
        develop,
        |p, v| p.depth_sculpt = (v / 100.0) as f32,
    ));
    let dev = develop.read(cx);
    let scene_summary = dev.semantic_summary();
    let sam_refining = dev.sam3_refining();
    let can_refine_sam = dev.can_refine_sam3();
    let depth_estimating = dev.depth_estimating();
    let has_depth = dev.has_depth();
    if phys.depth_sculpt > 0.0 {
        if depth_estimating {
            rows.push(hint("Estimating 3D depth…"));
        } else if !crate::depth::can_estimate() {
            rows.push(hint("Depth model not installed"));
        } else if has_depth {
            let d_scan = develop.clone();
            let d_sam = develop.clone();
            let label = if sam_refining {
                "Refining SAM 3…".to_string()
            } else {
                scene_summary.map_or_else(String::new, |s| format!("Scene: {s}"))
            };
            let mut actions = div().flex().items_center().gap(px(4.));
            if can_refine_sam {
                actions = actions.child(
                    div()
                        .id("phys-sam3-refine")
                        .px(px(7.))
                        .py(px(2.))
                        .rounded(px(6.))
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::secondary())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                        .on_click(move |_, _, cx| d_sam.update(cx, |d, cx| d.refine_sam3_now(cx)))
                        .child("Refine SAM 3"),
                );
            }
            actions = actions.child(
                div()
                    .id("phys-depth-scan")
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::secondary())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                    .on_click(move |_, _, cx| d_scan.update(cx, |d, cx| d.replay_depth_scan(cx)))
                    .child("Replay 3D scan"),
            );
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .px(px(2.))
                    .pb(px(4.))
                    .child(div().min_w_0().truncate().text_size(px(11.)).text_color(theme::tertiary()).child(label))
                    .child(actions)
                    .into_any_element(),
            );
        } else if sam_refining {
            rows.push(hint("Refining SAM 3…"));
        } else if let Some(summary) = scene_summary {
            rows.push(hint(format!("Scene: {summary}")));
        }
    } else if sam_refining {
        rows.push(hint("Refining SAM 3…"));
    } else if let Some(summary) = scene_summary {
        if can_refine_sam {
            let d_sam = develop.clone();
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(2.))
                    .pb(px(4.))
                    .child(div().min_w_0().truncate().text_size(px(11.)).text_color(theme::tertiary()).child(format!("Scene: {summary}")))
                    .child(
                        div()
                            .id("phys-sam3-refine")
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::secondary())
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                            .on_click(move |_, _, cx| d_sam.update(cx, |d, cx| d.refine_sam3_now(cx)))
                            .child("Refine SAM 3"),
                    )
                    .into_any_element(),
            );
        } else {
            rows.push(hint(format!("Scene: {summary}")));
        }
    }
    rows
}

fn physical_print_rows(film: &FilmSettings, phys: PhysicalRequest, marks: &HashSet<String>, develop: &Entity<Develop>) -> Rows {
    let preset = phys.stock.preset();
    let (preset_w, preset_t) = cmy_to_warmth_tint(preset.enlarger_cmy);
    let mut rows: Rows = Vec::new();
    rows.push(phys_slider(
        PhysSliderSpec { id: "enlargerEv", label: "Exposure", value: f64::from(phys.enlarger_ev), min: -3.0, max: 3.0, step: 0.05, decimals: 2, reset: f64::from(preset.enlarger_ev), rail: None },
        film,
        marks,
        develop,
        |p, v| p.enlarger_ev = v as f32,
    ));
    rows.push(phys_slider(
        PhysSliderSpec { id: "paperGrade", label: "Contrast", value: f64::from(phys.paper_grade), min: 0.5, max: 1.8, step: 0.02, decimals: 2, reset: f64::from(preset.paper_grade), rail: None },
        film,
        marks,
        develop,
        |p, v| p.paper_grade = v as f32,
    ));
    if phys.stock != PhysicalStock::TriX400 {
        let (warmth, tint) = cmy_to_warmth_tint(phys.enlarger_cmy);
        rows.push(phys_slider(
            PhysSliderSpec { id: "warmth", label: "Warmth", value: warmth.round(), min: -50.0, max: 50.0, step: 1.0, decimals: 0, reset: preset_w.round(), rail: Some(ColorRail::temp(0.5)) },
            film,
            marks,
            develop,
            |p, v| {
                let (_, t) = cmy_to_warmth_tint(p.enlarger_cmy);
                p.enlarger_cmy = warmth_tint_to_cmy(v, t);
            },
        ));
        rows.push(phys_slider(
            PhysSliderSpec { id: "tint", label: "Tint", value: tint.round(), min: -50.0, max: 50.0, step: 1.0, decimals: 0, reset: preset_t.round(), rail: Some(ColorRail::tint(0.5)) },
            film,
            marks,
            develop,
            |p, v| {
                let (w, _) = cmy_to_warmth_tint(p.enlarger_cmy);
                p.enlarger_cmy = warmth_tint_to_cmy(w, v);
            },
        ));
    }
    let (d, f) = (develop.clone(), film.clone());
    rows.push(
        Toggle::new("phys-auto", "Auto print", phys.auto_print, move |on, _, cx| {
            edit_phys_action(&d, &f, "autoPrint", format!("Auto print {}", if on { "on" } else { "off" }), move |p| p.auto_print = on)(cx);
        })
        .into_any_element(),
    );
    if crate::semantics::sam3::available() {
        let d_auto = develop.clone();
        rows.push(
            Toggle::new("phys-sam3-auto", "Auto SAM 3 scenes", crate::semantics::sam3::auto_refine_enabled(), move |on, _, cx| {
                d_auto.update(cx, |d, cx| d.set_sam3_auto(on, cx));
            })
            .into_any_element(),
        );
    }
    rows
}

fn physical_camera_rows(film: &FilmSettings, phys: PhysicalRequest, marks: &HashSet<String>, develop: &Entity<Develop>) -> Rows {
    let preset = phys.stock.preset();
    let mut rows: Rows = vec![
        phys_slider(
            PhysSliderSpec { id: "filmEv", label: "Film exposure", value: f64::from(phys.film_ev), min: -2.0, max: 3.0, step: 0.1, decimals: 1, reset: f64::from(preset.film_ev), rail: None },
            film,
            marks,
            develop,
            |p, v| p.film_ev = v as f32,
        ),
        hint("Overexpose (+EV) for open shadows & pastel highlights."),
        phys_slider(
            PhysSliderSpec { id: "pushStops", label: "Push / Pull", value: f64::from(phys.push_stops), min: -2.0, max: 3.0, step: 0.5, decimals: 1, reset: f64::from(preset.push_stops), rail: None },
            film,
            marks,
            develop,
            |p, v| p.push_stops = v as f32,
        ),
        phys_slider(
            PhysSliderSpec { id: "grain", label: "Grain", value: (f64::from(phys.grain) * 100.0).round(), min: 0.0, max: 200.0, step: 5.0, decimals: 0, reset: (f64::from(preset.grain) * 100.0).round(), rail: None },
            film,
            marks,
            develop,
            |p, v| p.grain = (v / 100.0) as f32,
        ),
        phys_slider(
            PhysSliderSpec { id: "halation", label: "Halation", value: (f64::from(phys.halation) * 100.0).round(), min: 0.0, max: 200.0, step: 5.0, decimals: 0, reset: (f64::from(preset.halation) * 100.0).round(), rail: None },
            film,
            marks,
            develop,
            |p, v| p.halation = (v / 100.0) as f32,
        ),
        phys_slider(
            PhysSliderSpec { id: "lensCharacter", label: "Lens character", value: (f64::from(phys.lens_character) * 100.0).round(), min: 0.0, max: 200.0, step: 5.0, decimals: 0, reset: (f64::from(preset.lens_character) * 100.0).round(), rail: None },
            film,
            marks,
            develop,
            |p, v| p.lens_character = (v / 100.0) as f32,
        ),
    ];
    if phys.stock == PhysicalStock::CineStill800T {
        let (d, f) = (develop.clone(), film.clone());
        rows.push(
            Toggle::new("phys-tungsten", "3200 K tungsten scene", phys.tungsten_filter, move |on, _, cx| {
                edit_phys_action(&d, &f, "tungstenFilter", format!("Tungsten scene {}", if on { "on" } else { "off" }), move |p| p.tungsten_filter = on)(cx);
            })
            .into_any_element(),
        );
    }
    rows
}

fn film_rows(film: &FilmSettings, marks: &HashSet<String>, stocks: &[Stock], develop: &Entity<Develop>, cx: &mut Context<FilmlabApp>) -> Rows {
    let mut rows: Rows = Vec::new();
    let available = |id: &str| stocks.iter().any(|s| s.id == id);
    let fallback_negative = available(DEFAULT_NEGATIVE).then(|| DEFAULT_NEGATIVE.to_string());
    let fallback_print = available(DEFAULT_PRINT).then(|| DEFAULT_PRINT.to_string());
    let mode_idx = if film.physical.is_some() {
        1
    } else if film.negative.is_some() && film.print.is_some() {
        2
    } else {
        0
    };
    let (d, f, fn_def, fp_def) = (develop.clone(), film.clone(), fallback_negative.clone(), fallback_print.clone());
    rows.push(
        Segmented::new(
            "film-process",
            vec![("Off".into(), mode_idx == 0), ("Physical".into(), mode_idx == 1), ("LUT".into(), mode_idx == 2)],
            move |i, _, cx| {
                let mut next = f.clone();
                let label = match i {
                    0 => {
                        next.physical = None;
                        next.negative = None;
                        next.print = None;
                        "Film off"
                    }
                    1 => {
                        next.physical = Some(f.physical_for(None));
                        "Physical film"
                    }
                    _ => {
                        next.physical = None;
                        if next.negative.is_none() {
                            next.negative = fn_def.clone();
                        }
                        if next.print.is_none() {
                            next.print = fp_def.clone();
                        }
                        "LUT film"
                    }
                };
                d.update(cx, |d, cx| d.edit_film(next, label, "film.process", cx));
            },
        )
        .label("Process")
        .into_any_element(),
    );

    if let Some(phys) = film.physical {
        rows.extend(physical_rows(film, phys, marks, develop, cx));
        return rows;
    }

    for (kind, label) in [(StockKind::Negative, "Negative"), (StockKind::Print, "Print"), (StockKind::Utility, "Utility")] {
        let current = match kind {
            StockKind::Negative => film.negative.clone(),
            StockKind::Print => film.print.clone(),
            StockKind::Utility => film.utility.clone(),
        };
        let mut options: Vec<(Option<String>, String)> = vec![(None, "None".into())];
        options.extend(stocks.iter().filter(|s| s.kind == kind).map(|s| (Some(s.id.clone()), s.label())));
        let shown = options.iter().find(|(id, _)| *id == current).map(|(_, l)| l.clone()).unwrap_or_else(|| "None".into());
        let listed: Vec<(bool, String)> = options.iter().map(|(id, l)| (*id == current, l.clone())).collect();
        let d = develop.clone();
        let restocked = Rc::new(Restocked { base: film.clone(), kind, options, fallback_negative: fallback_negative.clone(), fallback_print: fallback_print.clone() });
        let previewed = restocked.clone();
        rows.push(
            Picker::new(
                SharedString::from(format!("stock-{label}")),
                label,
                shown,
                move || listed.iter().map(|(checked, l)| Entry::Item { label: l.clone(), checked: *checked }).collect(),
                move |i, _, cx| {
                    let name = &restocked.options[i].1;
                    d.update(cx, |d, cx| d.edit_film(restocked.with(i), &format!("{label} {name}"), &format!("film.{label}"), cx));
                },
            )
            .on_hover(preview_film(develop, move |i| previewed.with(i)))
            .into_any_element(),
        );
    }
    rows
}

struct Restocked {
    base: FilmSettings,
    kind: StockKind,
    options: Vec<(Option<String>, String)>,
    fallback_negative: Option<String>,
    fallback_print: Option<String>,
}

impl Restocked {
    fn with(&self, option: usize) -> FilmSettings {
        let id = self.options[option].0.clone();
        let mut next = self.base.clone();
        next.physical = None;
        match self.kind {
            StockKind::Negative => {
                if id.is_some() && next.print.is_none() {
                    next.print = self.fallback_print.clone();
                }
                next.negative = id;
            }
            StockKind::Print => {
                if id.is_some() && next.negative.is_none() {
                    next.negative = self.fallback_negative.clone();
                }
                next.print = id;
            }
            StockKind::Utility => next.utility = id,
        }
        next
    }
}

fn needs_stock() -> AnyElement {
    div().py(px(4.)).text_size(px(13.)).text_color(theme::tertiary()).child("Choose a negative and a print to add halation, grain and dust.").into_any_element()
}

// why: Film Look Creator's own halation controls, as FilmVision's PowerGrade sets them
fn halation_rows(film: &FilmSettings, marks: &HashSet<String>, develop: &Entity<Develop>) -> Rows {
    let h = film.halation;
    let stock = crate::film::Halation::stock(film.gauge().unwrap_or_default());
    let edit = |develop: &Entity<Develop>, film: &FilmSettings, key: &'static str, label: String, change: Box<dyn Fn(&mut crate::film::Halation)>| {
        let mut next = film.clone();
        change(&mut next.halation);
        let d = develop.clone();
        move |cx: &mut App| d.update(cx, |d, cx| d.edit_film(next.clone(), &label, &format!("film.halation.{key}"), cx))
    };
    let (d, f) = (develop.clone(), film.clone());
    let mut rows: Rows = vec![
        Toggle::new("hal-on", "Halation", h.enabled(), move |on, _, cx| edit(&d, &f, "on", format!("Halation {}", if on { "on" } else { "off" }), Box::new(move |h| h.on = Some(on)))(cx))
            .into_any_element(),
    ];
    let slider = |id: &'static str, label: &'static str, value: f64, (min, max, step): (f64, f64, f64), reset: f64, rail: Option<ColorRail>, apply: fn(&mut crate::film::Halation, f64)| {
        let (d, f) = (develop.clone(), film.clone());
        ParamSlider::new(id, label, value, min, max)
            .step(step)
            .fallback(reset)
            .disabled(!h.enabled())
            .when_some(rail, ParamSlider::rail)
            .agent(marks.contains(&format!("film.halation.{id}")))
            .on_change(move |v, _, cx| edit(&d, &f, id, format!("Halation {} {v}", label.to_lowercase()), Box::new(move |h| apply(h, v)))(cx))
            .into_any_element()
    };
    let (percent, halation_hue) = ((0.0, 100.0, 1.0), h.hue.unwrap_or(0.45));
    rows.push(slider("amount", "Amount", (h.amount * 100.0).round(), percent, stock.amount * 100.0, None, |h, v| h.amount = v / 100.0));
    rows.push(slider("hue", "Hue", (halation_hue * 100.0).round(), percent, 45.0, Some(ColorRail::HalationHue), |h, v| h.hue = Some(v / 100.0)));
    rows.push(slider("sat", "Saturation", (h.sat.unwrap_or(1.0) * 100.0).round(), percent, 100.0, Some(ColorRail::HalationSaturation { halation_hue }), |h, v| h.sat = Some(v / 100.0)));
    rows.push(slider("radius", "Radius", h.radius, (1.0, 10.0, 0.1), stock.radius, None, |h, v| h.radius = v));
    let (d, f) = (develop.clone(), film.clone());
    let only = h.highlights_only.unwrap_or(true);
    rows.push(
        Toggle::new("hal-highlights", "Highlights only", only, move |on, _, cx| {
            edit(&d, &f, "highlightsOnly", format!("Halation highlights only {}", if on { "on" } else { "off" }), Box::new(move |h| h.highlights_only = Some(on)))(cx)
        })
        .into_any_element(),
    );
    rows
}

fn grain_rows(film: &FilmSettings, marks: &HashSet<String>, develop: &Entity<Develop>) -> Rows {
    let g = film.grain;
    let stills = g.structure == Structure::Stills;
    let reset = Gauge::default();
    let (fallback, fallback_blur) = if stills { (reset.grain(), reset.blur()) } else { (reset.cine_grain(), reset.cine_blur()) };
    let gauge = film.gauge();
    let mut options: Vec<(SharedString, bool)> = GAUGES.iter().map(|g| (SharedString::from(g.label()), Some(*g) == gauge)).collect();
    if gauge.is_none() {
        options.push(("Custom".into(), true));
    }
    let (d, f) = (develop.clone(), film.clone());
    let mut rows: Rows = vec![
        Segmented::new("gauge", options, move |i, _, cx| {
            let Some(gauge) = GAUGES.get(i) else { return };
            let mut next = f.clone();
            next.grain = gauge.grain();
            next.blur = gauge.blur();
            next.halation.radius = gauge.halation_radius();
            d.update(cx, |d, cx| d.edit_film(next, &format!("Gauge {} mm", gauge.label()), "film.gauge", cx));
        })
        .label("Gauge")
        .into_any_element(),
    ];
    let (d, f) = (develop.clone(), film.clone());
    rows.push(
        Segmented::new("grain-structure", vec![("Stills".into(), stills), ("Cine".into(), !stills)], move |i, _, cx| {
            let structure = if i == 0 { Structure::Stills } else { Structure::Cine };
            if structure == f.grain.structure {
                return;
            }
            let mut next = f.clone();
            match f.grain_gauge() {
                Some(gauge) if structure == Structure::Stills => (next.grain, next.blur) = (gauge.grain(), gauge.blur()),
                Some(gauge) => (next.grain, next.blur) = (gauge.cine_grain(), gauge.cine_blur()),
                None => next.grain.structure = structure,
            }
            let label = format!("Grain structure {}", if i == 0 { "stills" } else { "cine" });
            d.update(cx, |d, cx| d.edit_film(next, &label, "film.grain.structure", cx));
        })
        .label("Structure")
        .into_any_element(),
    );
    let slider = |id: &'static str, label: &'static str, value: f64, min: f64, max: f64, step: f64, reset: f64, apply: fn(&mut FilmSettings, f64)| {
        let (d, f) = (develop.clone(), film.clone());
        ParamSlider::new(id, label, value, min, max)
            .step(step)
            .fallback(reset)
            .agent(marks.contains(id))
            .on_change(move |v, _, cx| {
                let mut next = f.clone();
                apply(&mut next, v);
                d.update(cx, |d, cx| d.edit_film(next, &format!("{label} {v}"), id, cx));
            })
            .into_any_element()
    };
    rows.push(slider("film.grain.amount", "Amount", (g.amount * 1000.0).round() / 10.0, 0.0, 100.0, 0.5, fallback.amount * 100.0, |f, v| f.grain.amount = v / 100.0));
    rows.push(slider("film.grain.size", "Size", g.size, 0.0, 4.0, 0.1, fallback.size, |f, v| f.grain.size = v));
    rows.push(slider("film.grain.softness", "Softness", (g.softness * 100.0).round(), 0.0, 100.0, 1.0, fallback.softness * 100.0, |f, v| f.grain.softness = v / 100.0));
    if stills {
        rows.push(slider("film.grain.color", "Color", (g.color * 100.0).round(), 0.0, 100.0, 1.0, fallback.color * 100.0, |f, v| f.grain.color = v / 100.0));
        rows.push(slider("film.grain.highlights", "Highlights", (g.highlights * 100.0).round(), 0.0, 100.0, 1.0, fallback.highlights * 100.0, |f, v| f.grain.highlights = v / 100.0));
    }
    rows.push(slider("film.grain.defocus", "Defocus", ((1.0 - g.defocus) * 100.0).round(), 0.0, 50.0, 1.0, (1.0 - fallback.defocus) * 100.0, |f, v| f.grain.defocus = 1.0 - v / 100.0));
    rows.push(slider("film.blur", "Film blur", (film.blur * 1000.0).round() / 10.0, 0.0, 20.0, 0.5, fallback_blur * 100.0, |f, v| f.blur = v / 100.0));
    rows
}

fn dust_rows(film: &FilmSettings, marks: &HashSet<String>, develop: &Entity<Develop>) -> Rows {
    let dust = film.dust.unwrap_or(crate::film::STOCK_DUST);
    let (d, f) = (develop.clone(), film.clone());
    let mut rows: Rows = vec![
        Toggle::new("dust-on", "Dust specks", dust.on, move |on, _, cx| {
            let mut next = f.clone();
            next.dust = Some(crate::film::Dust { on, ..dust });
            d.update(cx, |d, cx| d.edit_film(next, if on { "Dust on" } else { "Dust off" }, "film.dust.on", cx));
        })
        .into_any_element(),
    ];
    let (d, f) = (develop.clone(), film.clone());
    rows.push(
        ParamSlider::new("dust-size", "Size", dust.size, 1.2, 4.0)
            .step(0.01)
            .fallback(1.758)
            .disabled(!dust.on)
            .agent(marks.contains("film.dust.size"))
            .on_change(move |v, _, cx| {
                let mut next = f.clone();
                next.dust = Some(crate::film::Dust { size: v, ..dust });
                d.update(cx, |d, cx| d.edit_film(next, &format!("Dust size {v:.2}"), "film.dust.size", cx));
            })
            .into_any_element(),
    );
    let (d, f) = (develop.clone(), film.clone());
    rows.push(
        ParamSlider::new("dust-softness", "Softness", dust.softness * 100.0, 0.0, 50.0)
            .step(0.5)
            .fallback(24.5)
            .disabled(!dust.on)
            .agent(marks.contains("film.dust.softness"))
            .on_change(move |v, _, cx| {
                let mut next = f.clone();
                next.dust = Some(crate::film::Dust { softness: v / 100.0, ..dust });
                d.update(cx, |d, cx| d.edit_film(next, &format!("Dust softness {v}"), "film.dust.softness", cx));
            })
            .into_any_element(),
    );
    rows
}

fn white_balance_rows(facts: &Facts, settings: &Settings, marks: &HashSet<String>, develop: &Entity<Develop>) -> Rows {
    let view = core::white_balance_of(facts, settings);
    let mode = saved_as(view.mode);
    let (temp, tint) = if view.kelvin { ((2000.0, 12000.0, 50.0), (-150.0, 150.0, 1.0)) } else { ((-100.0, 100.0, 1.0), (-100.0, 100.0, 1.0)) };
    let current = WB_MODES.iter().find(|(v, _)| *v == mode).map(|(_, l)| *l).unwrap_or("Custom");
    let modes: Vec<(&str, &str)> = WB_MODES.iter().copied().filter(|(v, _)| *v != "custom" || mode == "custom").collect();
    let listed: Vec<(bool, String)> = modes.iter().map(|(v, l)| (*v == mode, l.to_string())).collect();
    let d = develop.clone();
    let mode_rows = Picker::new(
        "wb-mode",
        "White balance",
        current,
        move || listed.iter().map(|(c, l)| Entry::Item { label: l.clone(), checked: *c }).collect(),
        move |i, _, cx| {
            let (mode, label) = modes[i];
            d.update(cx, |d, cx| {
                d.command("develop.wb", json!({"mode": mode}), &format!("White balance {label}"), "wb.mode", cx);
            });
        },
    );
    let (shot_temp, shot_tint) = as_shot(facts, &view);
    let neutral = |value: f64, (min, max, _): (f64, f64, f64)| ((value - min) / (max - min)).clamp(0.0, 1.0);
    let (temp_rail, tint_rail) = (ColorRail::temp(neutral(shot_temp, temp)), ColorRail::tint(neutral(shot_tint, tint)));
    let wb = |id: &'static str, label: &'static str, value: f64, (min, max, step): (f64, f64, f64), rail: ColorRail| {
        let d = develop.clone();
        ParamSlider::new(id, label, value, min, max)
            .step(step)
            .decimals(0)
            .rail(rail)
            .agent(marks.contains(id))
            .on_change(move |v, _, cx| {
                d.update(cx, |d, cx| d.edit_controls(&[(id, v)], &format!("{label} {}", v.round()), cx));
            })
            .into_any_element()
    };
    vec![mode_rows.into_any_element(), wb("wb.temp", "Temp", view.temp, temp, temp_rail), wb("wb.tint", "Tint", view.tint, tint, tint_rail)]
}

fn as_shot(facts: &Facts, view: &WhiteBalanceView) -> (f64, f64) {
    if !view.kelvin {
        return (0.0, 0.0);
    }
    static SHOT: LazyLock<Settings> = LazyLock::new(|| {
        let mut s = Settings::from(core::DevelopSettings::default());
        s.edit().wb.mode = WbMode::AsShot;
        s
    });
    let v = core::white_balance_of(facts, &SHOT);
    (v.temp, v.tint)
}

fn row(app: &FilmlabApp, r: &'static Row, ctx: &Ctx, rows: &mut Rows, cx: &mut Context<FilmlabApp>) {
    let develop = &app.develop;
    match r {
        Row::Slider(id, label) => rows.extend(control(*id, *label, ctx, develop)),
        Row::HueRange { low, high, label, hues } => rows.extend(hue_range(low, high, label, *hues, ctx, develop, &app.ui.placed)),
        Row::Toggle(section, field, label) => {
            let on = toggled(&ctx.settings, section, field);
            let d = develop.clone();
            rows.push(
                Toggle::new(SharedString::from(format!("{section}.{field}")), *label, on, move |next, _, cx| {
                    d.update(cx, |d, cx| d.edit_settings(json!({ *section: { *field: next } }), &format!("{label} {}", if next { "on" } else { "off" }), &format!("{section}.{field}"), cx));
                })
                .into_any_element(),
            );
        }
        Row::Treatment => {
            let bw = ctx.settings.treatment == Treatment::Bw;
            let d = develop.clone();
            rows.push(
                Segmented::new("treatment", vec![("Color".into(), !bw), ("B&W".into(), bw)], move |i, _, cx| {
                    let (value, label) = if i == 1 { ("bw", "Black & white") } else { ("color", "Color") };
                    d.update(cx, |d, cx| d.edit_settings(json!({"treatment": value}), label, "treatment", cx));
                })
                .label("Treatment")
                .into_any_element(),
            );
        }
        Row::WhiteBalance => rows.extend(white_balance_rows(&ctx.facts, &ctx.settings, &ctx.marks, develop)),
        Row::FilmStock => rows.extend(film_rows(&ctx.film, &ctx.marks, &app.stocks, develop, cx)),
        Row::PhysicalPrint => {
            if let Some(phys) = ctx.film.physical {
                rows.extend(physical_print_rows(&ctx.film, phys, &ctx.marks, develop));
            }
        }
        Row::PhysicalCamera => {
            if let Some(phys) = ctx.film.physical {
                rows.extend(physical_camera_rows(&ctx.film, phys, &ctx.marks, develop));
            }
        }
        Row::Halation | Row::Grain | Row::Dust if ctx.film.physical.is_some() => {}
        Row::Halation if ctx.film.is_on() => rows.extend(halation_rows(&ctx.film, &ctx.marks, develop)),
        Row::Grain if ctx.film.is_on() => rows.extend(grain_rows(&ctx.film, &ctx.marks, develop)),
        Row::Dust if ctx.film.is_on() => rows.extend(dust_rows(&ctx.film, &ctx.marks, develop)),
        Row::Halation | Row::Grain | Row::Dust => rows.push(needs_stock()),
        Row::Mixer => {
            let bw = ctx.settings.treatment == Treatment::Bw;
            if bw {
                for band in MIXER_BANDS {
                    rows.extend(control(format!("bw.{band}"), sentence(band), ctx, develop));
                }
            } else {
                let me = cx.entity();
                rows.push(
                    Segmented::new("mixer-channel", ["Hue", "Sat", "Lum", "Point"].iter().enumerate().map(|(i, l)| (SharedString::from(*l), i == app.ui.mixer)).collect(), move |i, _, cx| {
                        me.update(cx, |app, cx| {
                            app.ui.mixer = i;
                            cx.notify();
                        })
                    })
                    .label("Adjust")
                    .into_any_element(),
                );
                if app.ui.mixer == 3 {
                    rows.extend(point_color_rows(app, ctx, develop, cx));
                } else {
                    let channel = ["hue", "sat", "lum"][app.ui.mixer.min(2)];
                    for band in MIXER_BANDS {
                        rows.extend(control(format!("mixer.{band}.{channel}"), sentence(band), ctx, develop));
                    }
                }
            }
        }
        Row::Grading => {
            let region = GRADING_REGIONS[app.ui.grading];
            rows.push(grading_wheels(app, ctx, develop, cx));
            rows.push(hint("Drag inside a wheel to tint that range. The ringed one is edited below."));
            for (part, label) in [("hue", "Hue"), ("sat", "Saturation"), ("lum", "Luminance")] {
                rows.extend(control(format!("grading.{region}.{part}"), label, ctx, develop));
            }
            rows.extend(control("grading.blending", "Blending", ctx, develop));
            rows.extend(control("grading.balance", "Balance", ctx, develop));
        }
        Row::ToneCurve => rows.extend(tone_curve(app, ctx, develop, cx)),
        Row::VignetteStyle => {
            let style = saved_as(ctx.settings.vignette.style);
            let styles = [("highlightPriority", "Highlight"), ("colorPriority", "Color"), ("paintOverlay", "Paint")];
            let d = develop.clone();
            rows.push(
                Segmented::new("vignette-style", styles.iter().map(|(v, l)| (SharedString::from(*l), *v == style)).collect(), move |i, _, cx| {
                    let value = styles[i].0;
                    d.update(cx, |d, cx| d.edit_settings(json!({"vignette": {"style": value}}), "Vignette style", "vignette.style", cx));
                })
                .label("Style")
                .into_any_element(),
            );
        }
        Row::Group(title, children) => {
            let mut inner: Rows = Vec::new();
            for child in children.iter() {
                row(app, child, ctx, &mut inner, cx);
            }
            rows.push(div().flex().flex_col().gap(px(theme::GAP)).child(header(*title)).children(inner).into_any_element());
        }
    }
}

/// Whether a section's switch (`optics.lens_profile`) is on.
fn toggled(settings: &Settings, section: &str, field: &str) -> bool {
    match (section, field) {
        ("optics", "remove_ca") => settings.optics.remove_ca,
        ("optics", "lens_profile") => settings.optics.lens_profile,
        _ => settings.to_value()[section][field].as_bool().unwrap_or(false),
    }
}

struct Ctx {
    facts: Arc<Facts>,
    settings: Settings,
    values: Arc<HashMap<String, f64>>,
    film: FilmSettings,
    /// Controls an agent set that nobody has changed since.
    marks: HashSet<String>,
}

// why: an agent's marks are counted per section so a closed section still says the agent worked in it
fn section_of_mark(id: &str) -> Option<&'static str> {
    static SLIDERS: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
        fn walk(section: &'static str, rows: &'static [Row], out: &mut HashMap<&'static str, &'static str>) {
            for r in rows {
                match r {
                    Row::Slider(id, _) => {
                        out.insert(*id, section);
                    }
                    Row::HueRange { low, high, .. } => {
                        out.insert(*low, section);
                        out.insert(*high, section);
                    }
                    Row::Group(_, children) => walk(section, children, out),
                    _ => {}
                }
            }
        }
        let mut out = HashMap::new();
        for s in SECTIONS {
            walk(s.id, s.rows, &mut out);
        }
        out
    });
    let prefixed = [
        ("film.physical.enlarger", "phys-print"),
        ("film.physical.paperGrade", "phys-print"),
        ("film.physical.autoPrint", "phys-print"),
        ("film.physical.warmth", "phys-print"),
        ("film.physical.tint", "phys-print"),
        ("film.physical.filmEv", "phys-camera"),
        ("film.physical.pushStops", "phys-camera"),
        ("film.physical.grain", "phys-camera"),
        ("film.physical.halation", "phys-camera"),
        ("film.physical.lensCharacter", "phys-camera"),
        ("film.physical.tungstenFilter", "phys-camera"),
        ("film.halation.", "halation"),
        ("film.grain.", "grain"),
        ("film.blur", "grain"),
        ("film.dust.", "dust"),
        ("film.", "film"),
        ("mixer.", "mixer"),
        ("bw.", "mixer"),
        ("grading.", "grading"),
        ("wb.", "color"),
        ("curve.", "curve"),
    ];
    prefixed.iter().find(|(p, _)| id.starts_with(p)).map(|(_, s)| *s).or_else(|| SLIDERS.get(id).copied())
}

fn agent_chip(count: usize) -> AnyElement {
    div()
        .flex_none()
        .h(px(16.))
        .px(px(6.))
        .rounded_full()
        .bg(theme::accent().opacity(0.12))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::accent())
        .child(format!("{} · {count}", crate::mcp::agent()))
        .into_any_element()
}

fn histogram(counts: &[u32]) -> impl IntoElement {
    const BINS: usize = 256;
    let ready = counts.len() >= BINS * 3;
    let (counts, peak) = if ready {
        let mut inner = [0u32; 3 * (BINS - 2)];
        let mut k = 0;
        for c in 0..3 {
            for b in 1..BINS - 1 {
                inner[k] = counts[c * BINS + b];
                k += 1;
            }
        }
        let idx = (inner.len() as f64 * 0.995) as usize;
        let (_, nth, _) = inner.select_nth_unstable(idx);
        (counts.to_vec(), f64::from((*nth).max(1)))
    } else {
        (Vec::new(), 1.0)
    };
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            if counts.len() < BINS * 3 {
                return;
            }
            let colors = [hsla(0.01, 0.9, 0.62, 0.55), hsla(0.35, 0.6, 0.6, 0.5), hsla(0.6, 0.9, 0.65, 0.55)];
            let w = f32::from(bounds.size.width) / BINS as f32;
            let h = f32::from(bounds.size.height);
            let bottom = bounds.bottom();
            for (c, color) in colors.into_iter().enumerate() {
                let mut path = PathBuilder::fill();
                path.move_to(point(bounds.left(), bottom));
                for b in 0..BINS {
                    let v = (f64::from(counts[c * BINS + b]) / peak).min(1.0) as f32 * (h - 2.0);
                    path.line_to(point(bounds.left() + px((b as f32 + 0.5) * w), bottom - px(v)));
                }
                path.line_to(point(bounds.right(), bottom));
                path.close();
                if let Ok(built) = path.build() {
                    window.paint_path(built, color);
                }
            }
        },
    )
    .h(px(60.))
    .w_full()
}

fn oklch_to_rgba(lum: f64, chroma: f64, hue_deg: f64) -> Rgba {
    let rad = hue_deg.to_radians();
    let a = chroma * rad.cos();
    let b = chroma * rad.sin();
    let l_ = lum + 0.396_337_777_4 * a + 0.215_803_757_3 * b;
    let m_ = lum - 0.105_561_345_8 * a - 0.063_854_172_8 * b;
    let s_ = lum - 0.089_484_177_5 * a - 1.291_485_548_0 * b;
    let (l, m, s) = (l_ * l_ * l_, m_ * m_ * m_, s_ * s_ * s_);
    let to_srgb = |c: f64| {
        let c = c.clamp(0.0, 1.0);
        (if c <= 0.003_130_8 { 12.92 * c } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }) as f32
    };
    let r = to_srgb(4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s);
    let g = to_srgb(-1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s);
    let bl = to_srgb(-0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s);
    Rgba { r, g, b: bl, a: 1.0 }
}

fn point_color_rows(app: &FilmlabApp, ctx: &Ctx, develop: &Entity<Develop>, cx: &mut Context<FilmlabApp>) -> Rows {
    let mut rows: Rows = Vec::new();
    let samples = &ctx.settings.point_colors;
    let picking = app.develop.read(cx).dropper == Some(Dropper::PointColor);
    let d_pick = develop.clone();
    let me = cx.entity();
    let active = if samples.is_empty() { 0 } else { app.ui.point_color_index.min(samples.len() - 1) };
    let swatches: Vec<AnyElement> = samples
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let me = me.clone();
            let selected = i == active;
            let color = oklch_to_rgba(p.lum, p.chroma, p.hue);
            div()
                .id(SharedString::from(format!("pc-swatch-{i}")))
                .size(px(22.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .border_2()
                .border_color(if selected { theme::primary() } else { hsla(0., 0., 0., 0.) })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    me.update(cx, |app, cx| {
                        app.ui.point_color_index = i;
                        cx.notify();
                    });
                })
                .child(div().size(px(14.)).rounded_full().bg(color))
                .into_any_element()
        })
        .collect();
    let d_del = develop.clone();
    rows.push(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .id("pc-pick")
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(theme::RADIUS))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(if picking { theme::selected() } else { theme::surface() })
                    .text_color(if picking { theme::accent() } else { theme::label() })
                    .hover(|s| s.bg(theme::surface_hover()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| d_pick.update(cx, |d, cx| d.toggle_dropper(Dropper::PointColor, cx)))
                    .child(icon::icon("color-picker", px(13.)))
                    .child("Pick"),
            )
            .child(div().flex_1().flex().items_center().gap(px(3.)).flex_wrap().children(swatches))
            .when(!samples.is_empty(), |d| {
                d.child(
                    div()
                        .id("pc-delete")
                        .size(px(24.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme::tertiary())
                        .hover(|s| s.bg(theme::hover()).text_color(theme::danger()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            d_del.update(cx, |d, cx| {
                                d.command("pointColor.delete", json!({"index": active}), "Remove point color", "pointColor.delete", cx);
                            });
                        })
                        .child(icon::icon("delete02", px(13.))),
                )
            })
            .into_any_element(),
    );
    if samples.is_empty() {
        rows.push(hint("Click Pick, then sample a color directly on the photo (up to 8 swatches)."));
        return rows;
    }
    let idx = active;
    for (field, label) in [
        ("hueShift", "Hue shift"),
        ("satShift", "Saturation shift"),
        ("lumShift", "Luminance shift"),
        ("range", "Range"),
        ("variance", "Variance"),
    ] {
        rows.extend(control(format!("pointColor.{idx}.{field}"), label, ctx, develop));
    }
    let ranges_open = app.ui.point_color_ranges;
    let me_r = me.clone();
    rows.push(
        div()
            .id("pc-ranges-toggle")
            .h(px(24.))
            .flex()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::tertiary())
            .hover(|s| s.text_color(theme::label()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                me_r.update(cx, |app, cx| {
                    app.ui.point_color_ranges = !app.ui.point_color_ranges;
                    cx.notify();
                });
            })
            .child("Ranges")
            .child(icon::icon(if ranges_open { "arrow-down01" } else { "arrow-right01" }, px(12.)))
            .into_any_element(),
    );
    if ranges_open {
        for (field, label) in [("hueRange", "Hue range"), ("satRange", "Saturation range"), ("lumRange", "Luminance range")] {
            rows.extend(control(format!("pointColor.{idx}.{field}"), label, ctx, develop));
        }
    }
    rows
}

fn bypass_key(id: &str) -> Option<&'static str> {
    match id {
        "film" => Some("film"),
        "light" => Some("light"),
        "color" => Some("color"),
        "detail" => Some("detail"),
        "effects" => Some("effects"),
        "optics" => Some("optics"),
        "calibration" => Some("calibration"),
        _ => None,
    }
}

fn histogram_card(app: &FilmlabApp, counts: &[u32], cx: &mut Context<FilmlabApp>) -> AnyElement {
    let d = app.develop.read(cx);
    let shadow_on = d.show_shadow_clipping;
    let highlight_on = d.show_highlight_clipping;
    let has_shadow_clip = counts.len() >= 768 && (counts[0] > 8 || counts[256] > 8 || counts[512] > 8);
    let has_highlight_clip = counts.len() >= 768 && (counts[255] > 8 || counts[511] > 8 || counts[767] > 8);
    let d_sh = app.develop.clone();
    let d_hi = app.develop.clone();
    div()
        .mt(px(4.))
        .mb(px(8.))
        .p(px(6.))
        .rounded(px(theme::RADIUS))
        .bg(theme::surface())
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .relative()
                .child(histogram(counts))
                .child(
                    div()
                        .id("clip-shadows")
                        .absolute()
                        .left(px(2.))
                        .top(px(2.))
                        .size(px(14.))
                        .rounded(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_size(px(9.))
                        .when(shadow_on, |d| d.bg(hsla(0.60, 0.85, 0.56, 0.30)).text_color(hsla(0.60, 0.90, 0.68, 1.0)))
                        .when(!shadow_on && has_shadow_clip, |d| d.text_color(theme::primary()))
                        .when(!shadow_on && !has_shadow_clip, |d| d.text_color(theme::tertiary()))
                        .hover(|s| s.bg(theme::hover()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| d_sh.update(cx, |d, cx| d.toggle_shadow_clipping(cx)))
                        .child("▲"),
                )
                .child(
                    div()
                        .id("clip-highlights")
                        .absolute()
                        .right(px(2.))
                        .top(px(2.))
                        .size(px(14.))
                        .rounded(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_size(px(9.))
                        .when(highlight_on, |d| d.bg(hsla(0.01, 0.85, 0.55, 0.30)).text_color(hsla(0.01, 0.90, 0.65, 1.0)))
                        .when(!highlight_on && has_highlight_clip, |d| d.text_color(theme::primary()))
                        .when(!highlight_on && !has_highlight_clip, |d| d.text_color(theme::tertiary()))
                        .hover(|s| s.bg(theme::hover()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| d_hi.update(cx, |d, cx| d.toggle_highlight_clipping(cx)))
                        .child("▲"),
                ),
        )
        .child(app.readout_slot.reserve())
        .into_any_element()
}

fn inspector_frame(app: &FilmlabApp, profiles: impl IntoElement, counts: &[u32], sections: Vec<AnyElement>, cx: &mut Context<FilmlabApp>) -> Stateful<Div> {
    let count = sections.len();
    div()
        .id("inspector-scroll")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(&app.ui.scroll)
        .px(px(12.))
        .pt(px(12.))
        .pb(px(8.))
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(28.))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::focus()).child("Develop"))
                .child(profiles),
        )
        .child(histogram_card(app, counts, cx))
        .children(sections.into_iter().enumerate().flat_map(move |(i, s)| {
            let mut parts = vec![s];
            if i + 1 < count {
                parts.push(div().h(px(1.)).bg(theme::divider()).into_any_element());
            }
            parts
        }))
}

// why: on a cold launch Develop shows the last frame at once while the photo opens behind it; the inspector holds its
// shape quietly until the controls are ready, rather than asking for a photo that is already on screen
fn opening(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let opening_id = app.develop.read(cx).photo_id.clone().or_else(|| app.selected.clone());
    let physical = opening_id.and_then(|id| app.library.read(cx).record(&id)?.state.as_ref()?.film()).is_some_and(|f| f.active_physical().is_some());
    let sections = if physical { PHYSICAL_SECTIONS } else { SECTIONS }
        .iter()
        .map(|section| {
            div()
                .h(px(36.))
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(theme::tertiary()).child(section.title))
                .child(div().opacity(0.4).child(icon::icon("arrow-right01", px(14.))))
                .into_any_element()
        })
        .collect();
    let profiles = div().h(px(26.)).w(px(84.)).rounded_full().bg(theme::surface());
    inspector_frame(app, profiles, &[], sections, cx).into_any_element()
}

pub fn inspector(app: &FilmlabApp, cx: &mut Context<FilmlabApp>) -> AnyElement {
    let d = app.develop.read(cx);
    let (Some(facts), Some(settings)) = (d.engine_facts(), d.settings.clone()) else {
        let opening_photo = d.status != Status::Failed && (d.photo_id.is_some() || app.selected.is_some());
        if opening_photo {
            return opening(app, cx);
        }
        return div().p_4().text_size(px(12.)).text_color(theme::tertiary()).child("Open a photo to develop it.").into_any_element();
    };
    let marks: HashSet<String> = d.agent_marks.keys().cloned().collect();
    let ctx = Ctx { values: d.control_values_arc(), facts, settings, film: d.film.clone().map(|f| f.normalized()).unwrap_or_default(), marks };
    let counts = d.fit.as_ref().map(|f| f.histogram.clone()).unwrap_or_default();
    let wb_picking = d.dropper == Some(Dropper::WhiteBalance);
    let applied_name = d
        .applied
        .as_ref()
        .filter(|a| a.photo_id == d.photo_id)
        .and_then(|a| app.rail.profile_name(&a.profile_id))
        .map(str::to_string);
    let mut sections: Vec<AnyElement> = Vec::new();
    let is_physical = ctx.film.active_physical().is_some();
    let list = if is_physical { PHYSICAL_SECTIONS } else { SECTIONS };
    for section in list {
        let open = app.ui.open.get(section.id).copied().unwrap_or(section.open);
        let me = cx.entity();
        let me_menu = me.clone();
        let id = section.id;
        let title = if id == "phys-print" {
            match ctx.film.physical {
                Some(p) if p.output_mode != PhysicalMode::Ra4 => "Scan",
                Some(p) if p.stock == PhysicalStock::Ektachrome100 => "Lightbox",
                _ => "Print",
            }
        } else {
            section.title
        };
        let bypass = bypass_key(id);
        let enabled = bypass.is_none_or(|k| app.develop.read(cx).section_enabled(k));
        let mut rows: Rows = Vec::new();
        if open {
            for r in section.rows {
                row(app, r, &ctx, &mut rows, cx);
            }
        }
        let group_name = SharedString::from(format!("sec-hdr-{id}"));
        let d_eye = app.develop.clone();
        let me_auto = cx.entity();
        let d_wb = app.develop.clone();
        sections.push(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id(SharedString::from(format!("section-{id}")))
                        .group(group_name.clone())
                        .h(px(36.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(4.))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |event, _, cx| {
                            if event.modifiers().alt {
                                me.update(cx, |app, cx| {
                                    app.develop.update(cx, |d, cx| d.reset_section(id, cx));
                                    app.show_hud(format!("Reset {title}"), None, cx);
                                });
                            } else {
                                me.update(cx, |app, cx| {
                                    let next = !open;
                                    app.ui.open.insert(id, next);
                                    preferences::update_session(|s| {
                                        s.open_sections.insert(id.to_string(), next);
                                    });
                                    cx.notify();
                                });
                            }
                        })
                        .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                            cx.stop_propagation();
                            let mut entries = vec![Entry::Tagged { label: format!("Reset {title}"), checked: false, tag: 1 }];
                            if bypass.is_some() {
                                entries.push(Entry::Tagged {
                                    label: if enabled { format!("Disable {title}") } else { format!("Enable {title}") },
                                    checked: !enabled,
                                    tag: 2,
                                });
                            }
                            let rx = popup_at(window, event.position, entries);
                            let me_menu = me_menu.clone();
                            cx.spawn(async move |cx| {
                                let Ok(Some(tag)) = rx.await else { return };
                                me_menu.update(cx, |app, cx| match tag {
                                    1 => {
                                        app.develop.update(cx, |d, cx| d.reset_section(id, cx));
                                        app.show_hud(format!("Reset {title}"), None, cx);
                                    }
                                    2 => {
                                        if let Some(bk) = bypass {
                                            app.develop.update(cx, |d, cx| d.toggle_section_enabled(bk, cx));
                                        }
                                    }
                                    _ => {}
                                });
                            })
                            .detach();
                        })
                        .child({
                            let marked = ctx.marks.iter().filter(|m| section_of_mark(m) == Some(id)).count();
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if enabled { theme::label() } else { theme::tertiary() })
                                        .child(title),
                                )
                                .when(marked > 0, |d| d.child(agent_chip(marked)))
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .when(id == "light" && !is_physical, |d| {
                                    d.child(
                                        div()
                                            .id("auto-tone-btn")
                                            .px(px(6.))
                                            .py(px(2.))
                                            .rounded(px(5.))
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme::tertiary())
                                            .hover(|s| s.bg(theme::hover()).text_color(theme::primary()))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                            .on_click(move |_, _, cx| me_auto.update(cx, |app, cx| app.run_auto_tone(cx)))
                                            .child("Auto"),
                                    )
                                })
                                .when(id == "color" && !is_physical, |d| {
                                    d.child(
                                        div()
                                            .id("wb-dropper-btn")
                                            .size(px(22.))
                                            .rounded(px(5.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(wb_picking, |d| d.bg(theme::selected()).text_color(theme::accent()))
                                            .when(!wb_picking, |d| d.text_color(theme::tertiary()).hover(|s| s.bg(theme::hover()).text_color(theme::primary())))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                            .on_click(move |_, _, cx| d_wb.update(cx, |d, cx| d.toggle_dropper(Dropper::WhiteBalance, cx)))
                                            .child(icon::icon("color-picker", px(13.))),
                                    )
                                })
                                .when_some(bypass, |d, bk| {
                                    d.child(
                                        div()
                                            .id(SharedString::from(format!("eye-{id}")))
                                            .size(px(22.))
                                            .rounded(px(5.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(enabled, |d| d.opacity(0.).group_hover(group_name.clone(), |s| s.opacity(0.85)).text_color(theme::tertiary()))
                                            .when(!enabled, |d| d.opacity(1.).text_color(theme::accent()))
                                            .hover(|s| s.bg(theme::hover()).opacity(1.))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                            .on_click(move |_, _, cx| d_eye.update(cx, |d, cx| d.toggle_section_enabled(bk, cx)))
                                            .child(icon::icon(if enabled { "view" } else { "view-off" }, px(13.))),
                                    )
                                })
                                .child(div().opacity(0.7).child(icon::icon(if open { "arrow-down01" } else { "arrow-right01" }, px(14.)))),
                        ),
                )
                .when(open, |d| d.child(div().flex().flex_col().gap(px(theme::GAP)).pb(px(10.)).when(!enabled, |d| d.opacity(0.5)).children(rows)))
                .into_any_element(),
        );
    }
    let me = cx.entity();
    let profiles_pill = div()
        .id("open-profiles")
        .h(px(26.))
        .max_w(px(152.))
        .px(px(9.))
        .rounded_full()
        .flex()
        .items_center()
        .gap(px(5.))
        .cursor_pointer()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .bg(if applied_name.is_some() { theme::selected() } else { theme::surface() })
        .text_color(if applied_name.is_some() { theme::primary() } else { theme::label() })
        .hover(|s| s.bg(if applied_name.is_some() { theme::fill_active() } else { theme::surface_hover() }))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            me.update(cx, |app, cx| {
                app.ui.profiles_open = true;
                cx.notify();
            })
        })
        .child(div().flex_none().child(icon::icon("bookmark02", px(13.))))
        .child(div().min_w_0().truncate().child(applied_name.unwrap_or_else(|| "Profiles".into())));
    inspector_frame(app, profiles_pill, &counts, sections, cx).into_any_element()
}
