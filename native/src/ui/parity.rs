use std::path::{Path, PathBuf};

use filmlab_engine::core::{self, Engine};
use serde_json::{Value, json};

use crate::film::{Dust, FilmSettings, Gauge, Grain, Halation, PhysicalFormat, PhysicalMode, PhysicalPaper, PhysicalRequest, PhysicalStock, render_film};
use crate::library::ensure_luts;
use crate::stocks::{DEFAULT_NEGATIVE, DEFAULT_PRINT};

const OTHER_NEGATIVE: &str = "Negative/Vision3 500T (High Density)";
const OTHER_PRINT: &str = "Print/I- Standard/Print SD1 Kodak 2383";

/// One parity check: its name, whether it passed and what it measured.
pub type Outcome = (String, bool, String);

// why: FILMLAB_CPU=1 keeps the film stage off the GPU for the whole process, so the two paths are compared across
// two runs: the GPU run renders these edits into FILMLAB_E2E_PARITY and the CPU run renders them again and compares
fn folder() -> Option<PathBuf> {
    std::env::var_os("FILMLAB_E2E_PARITY").map(PathBuf::from)
}

fn film() -> FilmSettings {
    let gauge = Gauge::G35;
    FilmSettings {
        negative: Some(DEFAULT_NEGATIVE.into()),
        print: Some(DEFAULT_PRINT.into()),
        utility: None,
        physical: None,
        halation: Halation::stock(gauge),
        grain: gauge.grain(),
        blur: gauge.blur(),
        dust: Some(Dust { on: true, size: 1.758, softness: 0.245 }),
        bypass: false,
    }
}

/// Two masks for the overlays to show: a radial one narrowed to the brighter tones, and a linear gradient. Their
/// adjustments leave saturation and hue alone, so the film stage can draw the overlay itself.
fn masked(settings: &Value) -> Value {
    let mut masked = settings.clone();
    masked["masks"] = json!([
        {"id": 1, "name": "Sky", "visible": true, "invert": false, "components": [
            {"op": "add", "invert": false, "shape": {"kind": "radial", "center": {"x": 0.45, "y": 0.4}, "rx": 0.2, "ry": 0.15, "angle": 20.0, "feather": 60.0, "invert": false}},
            {"op": "intersect", "invert": false, "shape": {"kind": "luminanceRange", "lo": 0.4, "hi": 1.0, "lo_feather": 0.1, "hi_feather": 0.1}}
        ], "adjust": {"exposure": -0.4, "temp": 8.0}},
        {"id": 2, "name": "Ground", "visible": true, "invert": false, "components": [
            {"op": "add", "invert": false, "shape": {"kind": "linear", "start": {"x": 0.5, "y": 0.6}, "end": {"x": 0.5, "y": 0.9}}}
        ], "adjust": {"exposure": 0.3, "contrast": 20.0}}
    ]);
    masked
}

/// The frame's pixels, read back from the GPU when the film stage presented them there.
fn pixels(mut frame: core::Frame) -> (Vec<u8>, bool) {
    match frame.take_gpu_frame().and_then(crate::gpu::take_presented) {
        Some(texture) => (texture.read_rgba().to_vec(), true),
        None => (frame.take_rgba(), false),
    }
}

fn physical(request: PhysicalRequest) -> Value {
    FilmSettings { physical: Some(request), ..FilmSettings::default() }.to_value()
}

fn render_view(engine: &mut Engine, settings: &str, name: &str, mut view: Value) -> Result<Vec<u8>, String> {
    let mut frame = engine.render("parity", settings, &view.to_string())?;
    let rgba = frame.take_rgba();
    if view["film"]["physical"].is_object() && filmlab_engine::gpu::installed() {
        view["zeroCopy"] = json!(true);
        let presented = engine.render("parity", settings, &view.to_string())?;
        let same_histogram = frame.histogram == presented.histogram;
        let (screen, on_gpu) = pixels(presented);
        if !on_gpu {
            return Err(format!("{name} did not present on the GPU"));
        }
        if screen != rgba || !same_histogram {
            return Err(format!("{name} presentation differs from readback, histogram matched {same_histogram}"));
        }
    }
    Ok(rgba)
}

/// The physical darkroom with each mask overlay on: drawn over the frame read back, and drawn by the GPU into the
/// frame it presents (`zeroCopy`), which the GPU run must have done.
fn mask_overlays(
    engine: &mut Engine,
    settings: &Value,
    w: usize,
    h: usize,
    emit: &mut impl FnMut(&str, Vec<u8>) -> Result<(), String>,
) -> Result<(), String> {
    let settings = masked(settings).to_string();
    let film = physical(PhysicalRequest::default());
    let one = |view: &str| json!({"kind": "mask", "id": 1, "view": view, "color": [255, 48, 48], "opacity": 60});
    let all = |view: &str| json!({"kind": "allMasks", "view": view, "color": [48, 160, 255], "opacity": 45});
    let window = [w / 3, h / 3, 1024.min(w / 2), 768.min(h / 2)];
    let views = [
        ("phys mask rubylith fit", one("color"), false, None),
        ("phys all masks contour fit", all("contour"), false, None),
        ("phys mask rubylith presented", one("color"), true, None),
        ("phys mask rubylith on b&w presented", one("colorOnBw"), true, None),
        ("phys mask on black presented", one("imageOnBlack"), true, None),
        ("phys mask on white presented", one("imageOnWhite"), true, None),
        ("phys mask matte presented", one("whiteOnBlack"), true, None),
        ("phys mask contour presented", one("contour"), true, None),
        ("phys all masks rubylith presented", all("color"), true, None),
        ("phys all masks contour presented", all("contour"), true, None),
        ("phys mask rubylith window presented", one("color"), true, Some(window)),
        ("phys all masks contour window presented", all("contour"), true, Some(window)),
    ];
    let on_gpu = filmlab_engine::gpu::installed();
    for (name, overlay, presented, window) in views {
        let mut view = match window {
            Some(window) => json!({"maxW": w, "maxH": h, "stages": "loupe-zoom", "applyCrop": true, "window": window}),
            None => json!({"maxW": 900, "maxH": 900, "stages": "loupe", "applyCrop": true}),
        };
        view["film"] = film.clone();
        view["overlay"] = overlay;
        view["zeroCopy"] = json!(presented);
        let (rgba, on_screen) = pixels(engine.render("parity", &settings, &view.to_string())?);
        if presented && on_gpu && !on_screen {
            return Err(format!("the {name} render was not presented on the GPU"));
        }
        emit(name, rgba)?;
    }
    Ok(())
}

fn renders(photo: &Path, mut emit: impl FnMut(&str, Vec<u8>) -> Result<(), String>) -> Result<(), String> {
    let bytes = std::fs::read(photo).map_err(|e| e.to_string())?;
    let probed: Value = serde_json::from_str(&core::probe(&photo.to_string_lossy(), &bytes)?).map_err(|e| e.to_string())?;
    let facts = probed["facts"].to_string();
    let mut engine = Engine::new();
    engine.load_vec("parity", &facts, bytes, 0)?;
    let other = render_film(Some(&FilmSettings { negative: Some(OTHER_NEGATIVE.into()), print: Some(OTHER_PRINT.into()), ..film() }));
    ensure_luts(&mut engine, other.as_ref())?;
    let film = render_film(Some(&film()));
    ensure_luts(&mut engine, film.as_ref())?;
    let cine = film.clone().map(|f| FilmSettings { grain: Gauge::G35.cine_grain(), blur: Gauge::G35.cine_blur(), ..f });
    let strong = film.clone().map(|f| FilmSettings { grain: Grain { amount: 0.6, color: 0.9, softness: 0.3, defocus: 0.9, ..f.grain }, ..f });
    let regrained = film.clone().map(|f| FilmSettings { grain: Grain { amount: 2.0 * f.grain.amount, ..f.grain }, ..f });
    let [film, cine, strong, other, regrained] = [film, cine, strong, other, regrained].map(|f| f.as_ref().map(FilmSettings::to_value));
    let mut settings = probed["defaults"].clone();
    settings["light"]["exposure"] = json!(0.35);
    settings["light"]["contrast"] = json!(20.0);
    settings["color"]["vibrance"] = json!(15.0);
    let overlays_settings = settings.clone();
    let settings = settings.to_string();
    let size: Value = serde_json::from_str(&core::native_size(&facts, &settings)?).map_err(|e| e.to_string())?;
    let (w, h) = (size[0].as_u64().unwrap_or(1) as usize, size[1].as_u64().unwrap_or(1) as usize);
    let fit = |edge, request| json!({"maxW": edge, "maxH": edge, "stages": "loupe", "applyCrop": true, "film": physical(request)});
    let detail = |window: [usize; 4], request| {
        json!({"maxW": w, "maxH": h, "stages": "loupe-zoom", "applyCrop": true, "window": window, "film": physical(request)})
    };
    let portra = PhysicalRequest::default();
    let bare = PhysicalRequest { format: PhysicalFormat::Mm6x7, lens_character: 0.0, halation: 0.0, ..portra };
    let slide = PhysicalRequest { stock: PhysicalStock::Ektachrome100, ..portra };
    let center = [w / 3, h / 3, 1024.min(w / 2), 768.min(h / 2)];
    let corner = [0, 0, 321.min(w), 289.min(h)];
    let views = [
        ("fit", json!({"maxW": 1600, "maxH": 1600, "stages": "loupe", "applyCrop": true, "film": film})),
        ("window", json!({"maxW": w, "maxH": h, "stages": "loupe-zoom", "applyCrop": true, "window": [w / 3, h / 3, 1024.min(w / 2), 768.min(h / 2)], "film": film})),
        ("cine window", json!({"maxW": w, "maxH": h, "stages": "loupe-zoom", "applyCrop": true, "window": [w / 3, h / 3, 1024.min(w / 2), 768.min(h / 2)], "film": cine})),
        ("strong stills window", json!({"maxW": w, "maxH": h, "stages": "loupe-zoom", "applyCrop": true, "window": [w / 3, h / 3, 1024.min(w / 2), 768.min(h / 2)], "film": strong})),
        ("other film 1", json!({"maxW": 400, "maxH": 400, "stages": "other 1", "applyCrop": true, "film": other})),
        ("other film 2", json!({"maxW": 500, "maxH": 500, "stages": "other 2", "applyCrop": true, "film": other})),
        ("other film 3", json!({"maxW": 600, "maxH": 600, "stages": "other 3", "applyCrop": true, "film": other})),
        ("other film 4", json!({"maxW": 700, "maxH": 700, "stages": "other 4", "applyCrop": true, "film": other})),
        ("regrained fit", json!({"maxW": 1600, "maxH": 1600, "stages": "loupe", "applyCrop": true, "film": regrained})),
        ("fit after it", json!({"maxW": 1200, "maxH": 1200, "stages": "after", "applyCrop": true, "film": film})),
        ("strong stills fit", json!({"maxW": 1600, "maxH": 1600, "stages": "loupe", "applyCrop": true, "film": strong})),
        ("strong stills small fit", json!({"maxW": 512, "maxH": 512, "stages": "small", "applyCrop": true, "film": strong})),
        ("phys portra400 ra4 fit", fit(1200, portra)),
        ("phys portra400 ra4 regrained", fit(1200, PhysicalRequest { grain: 1.6, ..portra })),
        ("phys portra400 6x7 bare", fit(900, bare)),
        ("phys portra400 ra4 window", detail(center, portra)),
        ("phys lens corner", detail(corner, PhysicalRequest { lens_character: 2.0, ..portra })),
        ("phys gold200 frontier", fit(800, PhysicalRequest { stock: PhysicalStock::Gold200, output_mode: PhysicalMode::Frontier, ..portra })),
        ("phys fuji400h noritsu", fit(800, PhysicalRequest { stock: PhysicalStock::Fuji400H, output_mode: PhysicalMode::Noritsu, ..portra })),
        ("phys cinestill800t tungsten", fit(800, PhysicalRequest { stock: PhysicalStock::CineStill800T, tungsten_filter: true, ..portra })),
        ("phys ektachrome100 ra4", fit(800, slide)),
        ("phys ektachrome100 noritsu", fit(800, PhysicalRequest { output_mode: PhysicalMode::Noritsu, ..slide })),
        ("phys trix400 ra4", fit(800, PhysicalRequest { stock: PhysicalStock::TriX400, ..portra })),
        ("phys small silver", fit(64, PhysicalRequest { stock: PhysicalStock::TriX400, ..portra })),
    ];
    for (name, view) in views {
        emit(name, render_view(&mut engine, &settings, name, view)?)?;
    }
    mask_overlays(&mut engine, &overlays_settings, w, h, &mut emit)?;

    let depth = std::sync::Arc::new(filmlab_engine::darkroom::DepthMap::synthetic(512, 342));
    engine.set_depth("parity", Some(depth));
    let scan = PhysicalRequest { output_mode: PhysicalMode::Noritsu, ..portra };
    let gold = PhysicalRequest {
        stock: PhysicalStock::Gold200,
        paper: PhysicalPaper::Endura,
        halation: 0.0,
        grain: 0.0,
        lens_character: 0.0,
        depth_sculpt: 0.75,
        ..portra
    };
    let depth_views = [
        ("phys 3d depth fit", fit(800, scan)),
        ("phys 3d depth window", json!({"maxW": 1600, "maxH": 1600, "stages": "loupe-zoom", "applyCrop": true, "window": [180, 120, 420, 320], "film": physical(scan)})),
        ("phys 3d depth bare", fit(800, gold)),
    ];
    for (name, view) in depth_views {
        emit(name, render_view(&mut engine, &settings, name, view)?)?;
    }
    Ok(())
}

/// In the GPU run: renders the edits on the GPU and keeps them for the CPU run.
pub fn record(photo: &Path) -> Vec<Outcome> {
    let Some(dir) = folder() else { return Vec::new() };
    let gpu = filmlab_engine::gpu::installed();
    let saved = std::fs::create_dir_all(&dir)
        .and_then(|_| std::fs::write(dir.join("photo"), photo.to_string_lossy().as_bytes()))
        .map_err(|e| e.to_string())
        .and_then(|_| renders(photo, |name, rgba| {
            std::fs::write(dir.join(format!("{name}.rgba")), rgba).map_err(|e| e.to_string())
        }));
    vec![("parity: the film stage renders the edits on the GPU".into(), gpu && saved.is_ok(), format!("gpu {gpu}, saved {saved:?}"))]
}

/// In the CPU run: renders the same edits on the CPU and compares them with the GPU's pixels.
pub fn compare() -> Vec<Outcome> {
    let Some(dir) = folder() else { return vec![("parity: FILMLAB_E2E_PARITY names the GPU run's folder".into(), false, String::new())] };
    let on_cpu = !filmlab_engine::gpu::installed();
    let photo = std::fs::read_to_string(dir.join("photo")).map(PathBuf::from);
    let mut checks = Vec::new();
    let mut compare = |name: &str, cpu: Vec<u8>| {
        let gpu = match std::fs::read(dir.join(format!("{name}.rgba"))) {
            Ok(bytes) => bytes,
            Err(error) => {
                checks.push((format!("parity: read the {name} render"), false, error.to_string()));
                return Ok(());
            }
        };
        let differ = gpu.iter().zip(&cpu).filter(|(a, b)| a != b).count();
        let worst = gpu.iter().zip(&cpu).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        let mean = cpu.iter().map(|b| f64::from(*b)).sum::<f64>() / cpu.len().max(1) as f64 / 255.0;
        let ok = on_cpu && gpu.len() == cpu.len() && differ == 0 && (0.02..0.98).contains(&mean);
        let detail = format!("{} bytes, {differ} differ, worst by {worst}, mean {mean:.3}, cpu only {on_cpu}", cpu.len());
        checks.push((format!("parity: the {name} render is identical on the GPU and the CPU"), ok, detail));
        Ok(())
    };
    if let Err(error) = photo.map_err(|e| e.to_string()).and_then(|p| renders(&p, &mut compare)) {
        checks.push(("parity: the CPU renders the edits".into(), false, error));
    }
    checks
}
