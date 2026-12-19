use std::path::{Path, PathBuf};

use filmlab_engine::core::{Engine, Frame, export_plan, probe, read_sidecar};
use filmlab_engine::darkroom::print::srgb_encode;
use filmlab_engine::darkroom::{Darkroom, DepthMap, FilmKind, Format, GrainPlan, OutputMode, Paper, PhysicalRequest, PrintMeter, Stock};
use filmlab_engine::film::Light;
use filmlab_engine::texture::{Region, Size};
use serde::Deserialize;
use serde_json::{Value, json};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn ricoh(max_edge: usize) -> (Engine, String, String) {
    let path = fixture(".cache/ricoh-gr3.dng");
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e} (run scripts/fixtures.sh)", path.display()));
    let probed: Value = serde_json::from_str(&probe("R0000001.DNG", &bytes).unwrap()).unwrap();
    let facts = probed["facts"].to_string();
    let mut engine = Engine::new();
    engine.load_vec("photo", &facts, bytes, max_edge).unwrap();
    (engine, facts, probed["defaults"].to_string())
}

fn vec3(value: &Value) -> [f32; 3] {
    Deserialize::deserialize(value).unwrap()
}

#[test]
fn parity_against_v9_probes() {
    let patches = [
        [0.11131316, 0.10097481, 0.06830433],
        [0.37184665, 0.3489565, 0.25891674],
        [0.18080457, 0.18949176, 0.34596628],
        [0.103059895, 0.13156447, 0.073055804],
    ];
    let references = [
        (Stock::Portra400, Paper::Endura, [[103, 62, 44], [196, 150, 120], [104, 144, 167], [80, 113, 62]]),
        (Stock::Gold200, Paper::Premier, [[102, 55, 34], [209, 155, 118], [92, 150, 177], [71, 112, 40]]),
        (Stock::Fuji400H, Paper::Crystal, [[109, 65, 49], [200, 156, 126], [102, 143, 164], [75, 106, 70]]),
        (Stock::CineStill800T, Paper::Crystal, [[99, 63, 52], [196, 153, 129], [103, 160, 185], [70, 108, 51]]),
        (Stock::Ektachrome100, Paper::Auto, [[124, 71, 53], [209, 163, 128], [101, 143, 184], [78, 110, 58]]),
        (Stock::TriX400, Paper::Fiber, [[69, 66, 63], [184, 181, 177], [150, 146, 142], [70, 67, 64]]),
    ];
    for (stock, paper, reference) in references {
        let req = PhysicalRequest { stock, paper, auto_print: false, ..PhysicalRequest::default() };
        let dark = Darkroom::new(req, Light::default(), 0.0);
        for (xyz, expected) in patches.into_iter().zip(reference) {
            let (_, linear, _) = dark.point_xyz_to_outputs(xyz, PrintMeter::default());
            let rgb = linear.map(|v| (srgb_encode(v) * 255.0).round() as u8);
            assert!(rgb.into_iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 1), "{stock:?} {xyz:?} gave {rgb:?}, expected {expected:?}");
        }
    }
    let probe_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.scratch/physical-film/v9_parity_probes.json");
    if !probe_path.exists() {
        return;
    }
    let data: Value = serde_json::from_str(&std::fs::read_to_string(&probe_path).unwrap()).unwrap();
    let macbeth_xyz: Vec<[f32; 3]> = data["inputs"]["macbeth"]["xyz"].as_array().unwrap().iter().map(vec3).collect();
    let ramp_xyz: Vec<[f32; 3]> = data["inputs"]["ramp"]["xyz"].as_array().unwrap().iter().map(vec3).collect();

    let mut worst_srgb_lin = 0.0f32;
    let mut worst_xyz = 0.0f32;
    let mut worst_rec2020 = 0.0f32;
    let mut worst_u8 = 0u8;
    let mut worst_case = String::new();
    let mut checked = 0usize;

    for case in data["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let tungsten = case["scene_kelvin"].as_f64().is_some();
        let ctrl = &case["controls"];
        let req = PhysicalRequest {
            stock: Stock::deserialize(&case["stock"]).unwrap(),
            paper: Option::<Paper>::deserialize(&case["paper"]).unwrap().unwrap_or_default(),
            output_mode: OutputMode::deserialize(&case["output_mode"]).unwrap(),
            film_ev: ctrl["film_ev"].as_f64().unwrap() as f32,
            push_stops: ctrl["push_stops"].as_f64().unwrap() as f32,
            auto_print: false,
            enlarger_ev: ctrl["enlarger_ev"].as_f64().unwrap() as f32,
            paper_grade: ctrl["paper_grade"].as_f64().unwrap() as f32,
            enlarger_cmy: vec3(&ctrl["enlarger_cmy"]),
            tungsten_filter: tungsten,
            print_to_grey_card: true,
            ..PhysicalRequest::default()
        };
        let dark = Darkroom::new(req, Light::default(), 0.0);
        let inputs = if case["input"].as_str().unwrap() == "macbeth" { &macbeth_xyz } else { &ramp_xyz };
        let expected = if case["no_flare"].is_object() { &case["no_flare"]["out"] } else { &case["out"] };
        let exp_srgb = expected["linear_srgb"].as_array().unwrap();
        let exp_xyz = expected["xyz"].as_array().unwrap();
        let exp_rec2020 = expected["rec2020"].as_array().unwrap();
        let exp_u8 = expected["srgb_u8"].as_array().unwrap();

        for (idx, &xyz_in) in inputs.iter().enumerate() {
            let (got_xyz, got_srgb, got_rec2020) = dark.point_xyz_to_outputs(xyz_in, PrintMeter::default());
            let want_srgb = vec3(&exp_srgb[idx]);
            let want_xyz = vec3(&exp_xyz[idx]);
            let want_rec2020 = vec3(&exp_rec2020[idx]);
            let want_u8 = exp_u8[idx].as_array().unwrap();
            for c in 0..3 {
                let ds = (got_srgb[c] - want_srgb[c]).abs();
                let dx = (got_xyz[c] - want_xyz[c]).abs();
                let dr = (got_rec2020[c] - want_rec2020[c]).abs();
                let gu = (srgb_encode(got_srgb[c]) * 255.0).round().clamp(0.0, 255.0) as u8;
                let wu = want_u8[c].as_u64().unwrap() as u8;
                let du = gu.abs_diff(wu);
                if ds > worst_srgb_lin {
                    worst_srgb_lin = ds;
                    worst_case = format!("{id}[{idx}].{c} got={:.6} want={:.6}", got_srgb[c], want_srgb[c]);
                }
                worst_xyz = worst_xyz.max(dx);
                worst_rec2020 = worst_rec2020.max(dr);
                worst_u8 = worst_u8.max(du);
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 1170, "expected all 1170 probe rows");
    assert!(worst_srgb_lin < 5e-4, "linear sRGB drift {worst_srgb_lin:.6} at {worst_case}");
    assert!(worst_xyz < 5e-4, "XYZ drift {worst_xyz:.6}");
    assert!(worst_rec2020 < 5e-4, "Rec.2020 drift {worst_rec2020:.6}");
    assert!(worst_u8 <= 1, "u8 drift {worst_u8} at {worst_case}");
}

#[test]
fn neutral_ramp_and_stock_modes_behave_physically() {
    let mid_xyz = [0.95047 * 0.18, 0.18, 1.08883 * 0.18];
    for stock in Stock::ALL {
        for mode in [OutputMode::Ra4, OutputMode::Noritsu, OutputMode::Frontier] {
            let req = PhysicalRequest { stock, output_mode: mode, auto_print: false, ..PhysicalRequest::default() };
            let dark = Darkroom::new(req, Light::default(), 0.0);
            let (_, mid, _) = dark.point_xyz_to_outputs(mid_xyz, PrintMeter::default());
            let (_, dark_px, _) = dark.point_xyz_to_outputs(mid_xyz.map(|v| v * 0.125), PrintMeter::default());
            let (_, bright_px, _) = dark.point_xyz_to_outputs(mid_xyz.map(|v| v * 4.0), PrintMeter::default());
            for c in 0..3 {
                assert!(dark_px[c] < mid[c] && mid[c] < bright_px[c], "{stock:?}/{mode:?} non-monotonic");
                assert!(mid[c] > 0.10 && mid[c] < 0.35, "{stock:?}/{mode:?} mid grey out of range: {}", mid[c]);
            }
        }
    }
}

fn zoom_error(engine: &mut Engine, settings: &str, film: Option<&Value>, [w, h]: [usize; 2]) -> (Frame, u8) {
    let mut zoom = |window: [usize; 4]| {
        let view = json!({"maxW": w, "maxH": h, "stages": "loupe-zoom", "applyCrop": true, "window": window, "film": film});
        engine.render("photo", settings, &view.to_string()).unwrap()
    };
    let whole = zoom([0, 0, w, h]);
    let part = zoom([100, 80, 200, 150]);
    assert_eq!((part.width, part.height), (200, 150));
    let mut worst = 0;
    for (y, row) in part.rgba.chunks_exact(part.width as usize * 4).enumerate() {
        let start = ((y + 80) * whole.width as usize + 100) * 4;
        for (a, b) in row.iter().zip(&whole.rgba[start..]) {
            worst = worst.max(a.abs_diff(*b));
        }
    }
    (whole, worst)
}

#[test]
fn real_dng_physical_render_window_and_export_agree() {
    let (mut engine, facts, _) = ricoh(1024);
    let xmp = std::fs::read_to_string(fixture("ricoh-gr3.xmp")).unwrap();
    let state_val: Value = serde_json::from_str(&read_sidecar(&facts, &xmp).unwrap()).unwrap();
    let settings = state_val["settings"].to_string();
    let state = state_val.to_string();

    for (stock, mode) in [
        ("portra400", "ra4"),
        ("gold200", "frontier"),
        ("fuji400h", "noritsu"),
        ("cinestill800t", "noritsu"),
        ("ektachrome100", "ra4"),
        ("trix400", "ra4"),
    ] {
        let film = json!({"physical": {"stock": stock, "outputMode": mode}});
        let fit_view = json!({"maxW": 640, "maxH": 640, "stages": "loupe", "applyCrop": true, "film": film});
        let fit = engine.render("photo", &settings, &fit_view.to_string()).unwrap();
        assert_eq!((fit.width, fit.height), (640, 426));
        let mean = fit.rgba.iter().enumerate().filter(|(i, _)| i % 4 != 3).map(|(_, &b)| f64::from(b)).sum::<f64>()
            / ((fit.width * fit.height * 3) as f64 * 255.0);
        assert!((0.10..0.85).contains(&mean), "{stock}/{mode} mean luma unexpected: {mean:.3}");
    }

    let film = json!({"physical": {"stock": "portra400", "outputMode": "ra4"}});
    let options = json!({"format": "png", "resize": {"mode": "longEdge", "value": 640}}).to_string();
    let plan: Value = serde_json::from_str(&export_plan(&facts, &state, &options).unwrap()).unwrap();
    let size = ["width", "height"].map(|key| plan[key].as_u64().unwrap() as usize);
    let (_, plain) = zoom_error(&mut engine, &settings, None, size);
    let (whole, grained) = zoom_error(&mut engine, &settings, Some(&film), size);
    assert!(grained <= plain.saturating_add(2), "window vs whole diff {grained}, plain {plain}");

    let exported = engine.export("photo", &facts, &state, &options, &film.to_string()).unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(exported)).read_info().unwrap();
    let mut data = vec![0; reader.output_buffer_size().unwrap()];
    let png = reader.next_frame(&mut data).unwrap();
    assert_eq!((png.width, png.height), (whole.width, whole.height));
    let pixels = data[..png.buffer_size()].chunks_exact(png.color_type.samples());
    let worst = pixels.zip(whole.rgba.as_chunks::<4>().0)
        .flat_map(|(export, zoom)| (0..3).map(move |c| export[c].abs_diff(zoom[c])))
        .max().unwrap();
    assert_eq!(worst, 0, "zoom differs from the exported print");
}

#[test]
fn mtf_fir_matches_gate0_reference() {
    use filmlab_engine::darkroom::mtf::fir_gaussian;

    let checks: [(f64, &[f32]); 3] = [
        (0.295254171, &[0.8727271, 0.07335915, -0.015522675, 0.0057999706]),
        (0.600790083, &[0.624127, 0.19331846, -0.011221402, 0.005839434]),
        (1.47017133, &[0.2713572, 0.21531758, 0.107566506, 0.03383516, 0.0066999625, 0.00083667756, 0.00006551465]),
    ];
    for (sigma, expected) in checks {
        let kernel = fir_gaussian(sigma, 3);
        assert_eq!(kernel.len(), expected.len() * 2 - 1);
        for (i, &value) in kernel.iter().enumerate() {
            assert!((value - expected[i.abs_diff(kernel.len() / 2)]).abs() < 2e-5, "sigma {sigma}, tap {i}");
        }
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.scratch/physical-film/v9_mtf_fir.json");
    if !path.exists() {
        return;
    }
    let data: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut checked = 0usize;
    for entry in data["response"].as_array().unwrap() {
        let Some(parts) = entry["kernels"]["gauss7"]["parts"].as_array() else { continue };
        for part in parts {
            let sigma = part["sigma_px"].as_f64().unwrap();
            let want = part["taps_f32"].as_array().unwrap();
            let got = fir_gaussian(sigma, 3);
            let r = got.len() / 2;
            if want.len() == r + 1 {
                for (k, wv) in want.iter().enumerate() {
                    let diff = (got[r + k] - wv.as_f64().unwrap() as f32).abs();
                    assert!(diff < 2e-5, "sigma {sigma} tap {k}: got {} want {}", got[r + k], wv);
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 20, "expected to verify >20 MTF FIR kernels, got {checked}");
}

#[test]
fn direct_srgb_print_matches_the_full_pipeline_for_fit_and_zoom() {
    let (mut engine, _, settings) = ricoh(512);
    for window in [None, Some([96, 64, 140, 128])] {
        let mut view = json!({
            "maxW": 480, "maxH": 480, "window": window,
            "stages": if window.is_some() { "loupe-zoom" } else { "loupe" },
            "film": {"physical": {"stock": "portra400", "enlargerCmy": [-10, 0, 5]}}
        });
        let direct = engine.render("photo", &settings, &view.to_string()).unwrap();
        engine.forget_views("photo");
        view["curveInput"] = json!(true);
        let reference = engine.render("photo", &settings, &view.to_string()).unwrap();
        assert!(direct.rgba == reference.rgba, "different sRGB pixels at {window:?}");
        assert_eq!(direct.histogram, reference.histogram);
    }
}

#[test]
fn draft_flips_use_the_right_photo_and_depth_in_the_crop_tool() {
    let (mut engine, _, defaults) = ricoh(512);
    let mut settings: Value = serde_json::from_str(&defaults).unwrap();
    engine.set_depth("photo", Some(DepthMap::synthetic(192, 128).into()));
    let view = |draft| json!({
        "maxW": 320, "maxH": 320, "applyCrop": false, "draft": draft,
        "stages": if draft { "draft" } else { "loupe" },
        "film": {"physical": {"stock": "portra400", "depthSculpt": 1.0}}
    }).to_string();
    let original = engine.render("photo", &defaults, &view(false)).unwrap();
    settings["crop"]["flip_h"] = json!(true);
    let flipped = settings.to_string();
    let draft = engine.render("photo", &flipped, &view(true)).unwrap();
    let settled = engine.render("photo", &flipped, &view(false)).unwrap();
    engine.forget_views("photo");
    let fresh = engine.render("photo", &flipped, &view(true)).unwrap();
    assert!(original.rgba != fresh.rgba, "horizontal flip left the scene unchanged");
    assert!(draft.rgba == fresh.rgba, "draft reused the unflipped depth field");
    assert!(settled.rgba == fresh.rgba, "the crop tool reused the unflipped image");
}

#[test]
fn rotating_a_depth_map_preserves_its_focal_length() {
    let map = DepthMap::synthetic(180, 120);
    let (_, horizontal) = map.resample(90, 60, [1.0 / 90.0, 0.0, 0.0, 0.0, 1.0 / 60.0, 0.0]);
    let (_, vertical) = map.resample(60, 90, [0.0, 1.0 / 90.0, 0.0, -1.0 / 60.0, 0.0, 1.0]);
    assert_eq!(horizontal, map.f_px * 0.5);
    assert_eq!(vertical, horizontal);
}

#[test]
fn depth_sculpt_works_and_matches_across_window_and_zero_strength() {
    let (mut engine, facts, defaults) = ricoh(1024);
    let film = |strength| json!({"physical": {"stock": "portra400", "outputMode": "noritsu", "depthSculpt": strength}});
    let film_2d = film(0.0);
    let film_3d = film(1.0);
    let view_fit = |film: &Value| json!({"maxW": 640, "maxH": 640, "stages": "loupe", "applyCrop": true, "film": film}).to_string();
    let base_2d = engine.render("photo", &defaults, &view_fit(&film_2d)).unwrap();

    engine.set_depth("photo", Some(DepthMap::synthetic(512, 342).into()));

    let zero_with_depth = engine.render("photo", &defaults, &view_fit(&film_2d)).unwrap();
    assert_eq!(base_2d.rgba, zero_with_depth.rgba, "depth_sculpt=0 must be bit-identical to 2D even when a DepthMap is attached");

    let full_3d = engine.render("photo", &defaults, &view_fit(&film_3d)).unwrap();
    let changed = base_2d.rgba.iter().zip(&full_3d.rgba).filter(|(a, b)| a != b).count();
    assert!(changed > base_2d.rgba.len() / 8, "depth_sculpt=1.0 should visibly sculpt the photo, only {changed} bytes moved");

    let (_, max_diff) = zoom_error(&mut engine, &defaults, Some(&film_3d), [640, 426]);
    assert!(max_diff <= 2, "3D depth zoomed window vs whole diff {max_diff} > 2");

    let edited = filmlab_engine::core::set_controls(
        &facts,
        &defaults,
        &json!({
            "light.exposure": 2.4,
            "light.contrast": 48.0,
            "light.whites": 75.0,
            "light.blacks": -50.0,
            "color.saturation": 60.0,
            "detail.sharpenAmount": 80.0,
            "optics.vignetting": 60.0
        })
        .to_string(),
    )
    .unwrap();
    let phys_from_edited = engine.render("photo", &edited, &view_fit(&film_2d)).unwrap();
    assert_eq!(base_2d.rgba, phys_from_edited.rgba, "physical mode must start from clean linear RAW and ignore digital Light/Color/sharpening/vignetting edits");

    for stock in Stock::ALL {
        let preset = stock.preset();
        assert_eq!(preset.stock, stock);
        assert_eq!(preset.push_stops, 0.0, "{stock:?} should start with normal development");
        let rendered = engine.render("photo", &defaults, &view_fit(&json!({"physical": preset}))).unwrap();
        let mean = rendered.rgba.as_chunks::<4>().0.iter().map(|p| (f64::from(p[0]) + f64::from(p[1]) + f64::from(p[2])) / 3.0).sum::<f64>()
            / (rendered.rgba.len() / 4) as f64;
        assert!((25.0..220.0).contains(&mean), "{stock:?} preset mean luma out of balanced range: {mean:.1}");
    }

    let mut brighter = film_2d.clone();
    brighter["physical"]["enlargerEv"] = json!(1.0);
    let lifted = engine.render("photo", &defaults, &view_fit(&brighter)).unwrap();
    let mean_rgb = |rgba: &[u8]| {
        let n = (rgba.len() / 4) as f64;
        let (mut r, mut g, mut b) = (0.0, 0.0, 0.0);
        for p in rgba.as_chunks::<4>().0 {
            r += f64::from(p[0]);
            g += f64::from(p[1]);
            b += f64::from(p[2]);
        }
        [r / n, g / n, b / n]
    };
    let luma = |rgb: [f64; 3]| 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
    let base_rgb = mean_rgb(&base_2d.rgba);
    assert!(luma(mean_rgb(&lifted.rgba)) > luma(base_rgb) + 12.0, "print enlargerEv +1.0 should brighten the print");

    let mut warmer = film_2d.clone();
    warmer["physical"]["enlargerCmy"] = json!([15.0, 0.0, -15.0]);
    let warm_rgb = mean_rgb(&engine.render("photo", &defaults, &view_fit(&warmer)).unwrap().rgba);
    assert!(warm_rgb[0] - warm_rgb[2] > base_rgb[0] - base_rgb[2] + 8.0, "positive warmth CMY should warm the print");

    let mut magenta = film_2d.clone();
    magenta["physical"]["enlargerCmy"] = json!([10.0, -20.0, 10.0]);
    let mag_rgb = mean_rgb(&engine.render("photo", &defaults, &view_fit(&magenta)).unwrap().rgba);
    let base_mg = 0.5 * (base_rgb[0] + base_rgb[2]) - base_rgb[1];
    let next_mg = 0.5 * (mag_rgb[0] + mag_rgb[2]) - mag_rgb[1];
    assert!(next_mg > base_mg + 8.0, "positive tint CMY should shift the print toward magenta");
}

#[test]
fn portra_preview_grain_tracks_an_area_reduced_print() {
    let (mut engine, _, settings) = ricoh(1536);
    let mut grain_rms = |edge: usize, block: usize| {
        let mut render = |grain| {
            let film = json!({"physical": {"stock": "portra400", "autoPrint": false, "grain": grain}});
            let view = json!({"maxW": edge, "maxH": edge, "stages": "loupe", "applyCrop": true, "film": film});
            engine.render("photo", &settings, &view.to_string()).unwrap()
        };
        let clean = render(0.0);
        let grained = render(1.0);
        let width = clean.width as usize;
        let height = clean.height as usize;
        let mut luma_energy = 0.0;
        let mut colour_energy = 0.0;
        let mut count = 0;
        for y in (0..=height - block).step_by(block) {
            for x in (0..=width - block).step_by(block) {
                let mut residual = [0.0; 3];
                for j in y..y + block {
                    for i in x..x + block {
                        let offset = (j * width + i) * 4;
                        for (c, sum) in residual.iter_mut().enumerate() {
                            *sum += f64::from(grained.rgba[offset + c]) - f64::from(clean.rgba[offset + c]);
                        }
                    }
                }
                let [r, g, b] = residual.map(|v| v / (block * block) as f64);
                let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                luma_energy += luma * luma;
                colour_energy += ((r - luma).powi(2) + (g - luma).powi(2) + (b - luma).powi(2)) / 3.0;
                count += 1;
            }
        }
        ((luma_energy / f64::from(count)).sqrt(), (colour_energy / luma_energy).sqrt())
    };
    let (preview, preview_colour) = grain_rms(480, 1);
    let (print, print_colour) = grain_rms(1440, 3);
    assert!((0.55..0.8).contains(&print), "print luma RMS {print}");
    assert!((0.85..1.2).contains(&(preview / print)), "preview {preview}, reduced print {print}");
    assert!((0.45..0.85).contains(&print_colour), "reduced print chroma/luma {print_colour}");
    assert!((preview_colour - print_colour).abs() < 0.15, "preview chroma/luma {preview_colour}, reduced print {print_colour}");
}

#[test]
fn equal_scan_pitch_preserves_grain_across_film_formats() {
    for stock in [Stock::Portra400, Stock::TriX400] {
        let sample = |format: Format, pixels_per_mm: usize| {
            let h = format.short_edge_mm() as usize * pixels_per_mm;
            let frame = Size { w: h * 3 / 2, h };
            let crop = Region { x: frame.w / 2 - 64, y: frame.h / 2 - 64, w: 128, h: 128 };
            let dark = Darkroom::new(PhysicalRequest { stock, format, ..PhysicalRequest::default() }, Light::default(), 0.0);
            let mut patch = vec![[1.0; 3]; crop.w * crop.h];
            GrainPlan::build(&dark, frame).unwrap().apply_cpu(&mut patch, frame, crop, stock.spec().image_layers);
            patch
        };
        let reference = sample(Format::Mm35, 100);
        for format in [Format::Mm6x7, Format::Mm4x5] {
            assert!(reference == sample(format, 100), "{stock:?} changed at the same scan pitch on {format:?}");
        }
        let energy = |patch: &[[f32; 3]]| patch.iter().map(|p| (p[0] - 1.0).powi(2)).sum::<f32>();
        assert!(energy(&sample(Format::Mm4x5, 24)) < energy(&reference) * 0.25);
    }
}

#[test]
fn diffuse_rms_granularity_at_density_one_through_a_48_micron_aperture() {
    use filmlab_engine::darkroom::spectral::{
        NEGATIVE_DENSITY_MAX, SLIDE_DENSITY_MAX, colorimetry, dye_density_lut, lookup_density_lut, negative_dyes, slide_view_lut,
    };

    let frame = Size { w: 6000, h: 4000 };
    let patch = Region::whole(320, 320);
    let diameter = 48 * frame.h / 24_000;
    let radius = diameter as f64 * 0.5;
    let offsets: Vec<_> = (0..diameter * diameter)
        .map(|i| (i % diameter, i / diameter))
        .filter(|&(x, y)| (x as f64 + 0.5 - radius).hypot(y as f64 + 0.5 - radius) < radius)
        .map(|(x, y)| y * patch.w + x)
        .collect();

    for (stock, target) in [(Stock::TriX400, 17.0), (Stock::Ektachrome100, 8.0), (Stock::Fuji400H, 4.0)] {
        let dark = Darkroom::new(PhysicalRequest { stock, ..PhysicalRequest::default() }, Light::default(), 0.0);
        let negative = &dark.negative;
        let slide = negative.spec.kind == FilmKind::Reversal;
        let density = if slide { negative.d_range.map(|v| v - 1.0) } else { [negative.fog + 1.0; 3] };
        let mut grain = vec![density; patch.w * patch.h];
        GrainPlan::build(&dark, frame).unwrap().apply_cpu(&mut grain, frame, patch, negative.spec.image_layers);
        let visual = match negative.spec.kind {
            FilmKind::Bw => None,
            FilmKind::Reversal => Some((slide_view_lut(), SLIDE_DENSITY_MAX)),
            FilmKind::Negative => {
                let (dyes, mask) = negative_dyes(negative.spec);
                let xyz = &colorimetry().w_xyz;
                Some((dye_density_lut(&dyes, &mask, xyz, NEGATIVE_DENSITY_MAX, xyz).into(), NEGATIVE_DENSITY_MAX))
            }
        };
        let transmission: Vec<_> = grain.into_iter().map(|pixel| {
            let d = if slide { std::array::from_fn(|c| negative.d_range[c] - pixel[c]) } else { pixel };
            let log_y = visual.as_ref().map_or(-d[0], |(lut, max)| lookup_density_lut(lut, *max as f32, d)[1]);
            10f64.powf(f64::from(log_y))
        }).collect();
        let mut readings = Vec::new();
        for y in (0..patch.h).step_by(diameter) {
            for x in (0..patch.w).step_by(diameter) {
                let light: f64 = offsets.iter().map(|&i| transmission[y * patch.w + x + i]).sum();
                readings.push(-(light / offsets.len() as f64).log10());
            }
        }
        let n = readings.len() as f64;
        let mean = readings.iter().sum::<f64>() / n;
        let rms = 1000.0 * (readings.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt();
        assert!((mean - 1.0 - f64::from(negative.fog)).abs() < 0.01, "{stock:?} density {mean}");
        assert!((rms / target - 1.0).abs() < 0.10, "{stock:?} granularity {rms}, expected {target}");
    }
}

#[test]
fn bloom_energy_does_not_depend_on_the_downsampling_grid() {
    use filmlab_engine::darkroom::BloomField;
    use filmlab_engine::film::Scene;

    let (w, h) = (1024, 683);
    let power = |x, intensity| {
        let mut rgb = vec![[0.0; 3]; w * h];
        rgb[(h / 2) * w + x] = [intensity; 3];
        let scene = Scene::from_rgb(w, h, rgb);
        let bloom = BloomField::build(&scene, 24.0, 1.0).unwrap();
        bloom.rgb.iter().map(|p| p[1]).sum::<f32>()
    };
    let reference = power(w / 2, 4.0);
    assert!((16.0 * power(w / 2, 0.25) / reference - 1.0).abs() < 1e-5);
    for x in w / 2 + 1..w / 2 + 9 {
        let difference = (power(x, 4.0) / reference - 1.0).abs();
        assert!(difference < 0.001, "moving the light to {x} changed the bloom by {difference}");
    }
}

#[test]
fn bloom_stays_centered_on_a_light_near_the_corner_when_zoomed() {
    use filmlab_engine::darkroom::BloomField;
    use filmlab_engine::darkroom::optics::{OpticsPlan, apply_optics_cpu};
    use filmlab_engine::film::Scene;

    let mut rgb = vec![[0.0; 3]; 480 * 320];
    rgb[40 * 480 + 55] = [1.0; 3];
    let bloom = BloomField::build(&Scene::from_rgb(480, 320, rgb), 24.0, 1.0).unwrap();
    let frame = Size { w: 1920, h: 1280 };
    let lens = OpticsPlan::build(frame, 24.0, 1.0);
    let crop = Region { x: 72, y: 12, w: 300, h: 300 };
    let source = crop.grown(lens.margin, frame);
    let black = vec![[0.0; 3]; source.w * source.h];
    let light = apply_optics_cpu(&black, source, crop, frame, &lens, Some(&bloom));
    let mut total = 0.0;
    let mut center = [0.0; 2];
    for (i, rgb) in light.iter().enumerate() {
        let power = f64::from(rgb[1]);
        total += power;
        center[0] += power * (crop.x + i % crop.w) as f64;
        center[1] += power * (crop.y + i / crop.w) as f64;
    }
    for (measured, pixel) in center.into_iter().zip([55.0, 40.0]) {
        let error = measured / total - ((pixel + 0.5) * 4.0 - 0.5);
        assert!(error.abs() < 0.01, "bloom shifted by {error} pixels");
    }
}

#[test]
fn lens_dispersion_separates_channels_without_creating_light_at_edges() {
    use filmlab_engine::darkroom::optics::{OpticsPlan, apply_optics_cpu};

    let frame = Size { w: 6000, h: 4000 };
    let lens = OpticsPlan::build(frame, 24.0, 1.5);
    let crop = Region { x: 50, y: 100, w: 90, h: 60 };
    let source = crop.grown(lens.margin, frame);
    let render = |left, right| {
        let light: Vec<_> = (0..source.w * source.h)
            .map(|i| [if source.x + i % source.w < 95 { left } else { right }; 3])
            .collect();
        apply_optics_cpu(&light, source, crop, frame, &lens, None)
    };
    let rising = render(0.0, 1.0);
    let falling = render(1.0, 0.0);
    let white = render(1.0, 1.0);
    let [red, green, blue] = rising[30 * crop.w + 45];
    assert!(red > green && green > blue);
    let peak_error = rising.as_flattened().iter()
        .zip(falling.as_flattened())
        .zip(white.as_flattened())
        .map(|((a, b), flat)| (a + b - flat).abs())
        .fold(0.0, f32::max);
    assert!(peak_error < 2e-6, "peak lens error {peak_error}");
}

#[test]
fn halation_preserves_uniform_highlights_and_spreads_point_light_linearly() {
    use filmlab_engine::darkroom::halation::HalationPlan;

    let frame = Size { w: 128, h: 96 };
    let region = Region::whole(frame.w, frame.h);
    let center = frame.w * (frame.h / 2) + frame.w / 2;
    for stock in [Stock::Portra400, Stock::CineStill800T, Stock::TriX400] {
        let spec = stock.spec();
        let plan = HalationPlan::build(spec, 0.025, 1.0, [0.0; 4]);
        let scatter = |background, peak| {
            let mut plane = vec![background; frame.w * frame.h];
            plane[center] = peak;
            plan.apply_cpu(vec![plane; spec.sensing_layers], region, region, frame)
        };
        let white = scatter(8.0, 8.0);
        assert!(white.iter().flatten().all(|v| (v - 8.0).abs() < 0.0001), "{stock:?}");
        let dim = scatter(0.0, 1.0);
        let bright = scatter(0.0, 8.0);
        assert!(dim[0][center + 1] > 0.00001);
        for (&a, &b) in dim.iter().flatten().zip(bright.iter().flatten()) {
            assert!((a * 8.0 - b).abs() < 0.00001, "{stock:?} {a} {b}");
        }
    }
}

#[test]
fn meters_do_not_lock_onto_repeating_columns() {
    use filmlab_engine::film::Scene;

    let stripes = |w, h, phase| {
        let pixels = (0..w * h).map(|i| if (i + phase) % 4 == 0 { [1.44; 3] } else { [0.18; 3] }).collect();
        Scene::from_rgb(w, h, pixels)
    };
    let slide = PhysicalRequest { stock: Stock::Ektachrome100, lens_character: 0.0, ..PhysicalRequest::default() };
    let negative = Darkroom::new(PhysicalRequest::default(), Light::default(), 0.0);
    let meter = |w, h, phase| {
        let scene = stripes(w, h, phase);
        negative.scan(&negative.textured_on_cpu(&scene, Region::whole(w, h))).unwrap()
    };
    let dense = meter(600, 64, 0);
    for phase in [0, 1] {
        let dark = Darkroom::for_scene(slide, Light::default(), &stripes(600, 400, phase));
        assert!((dark.effective_film_ev + 1.0625).abs() < 0.001);
        assert_eq!(meter(4000, 60, phase), dense);
    }
}

#[test]
fn bright_windows_preserve_negative_midtones_and_protect_slide_highlights() {
    let mut stops = vec![-2.0; 1000];
    stops[..100].fill(-4.0);
    stops[900..].fill(4.0);
    let colour = vec![[0.0; 3]; stops.len()];
    let weights = vec![1.0; stops.len()];
    let print = PrintMeter::measure(&stops, &colour, &weights, 3, 0.4, 3.0, false);
    let slide = PrintMeter::measure(&stops, &colour, &weights, 3, 0.75, 1.5, true);
    assert!((0.4..1.0).contains(&print.auto_ev), "{print:?}");
    assert!((0.8..0.94).contains(&print.auto_grade), "{print:?}");
    assert!(slide.auto_ev < -1.5 && slide.auto_grade >= 0.94, "{slide:?}");
}

#[test]
fn thumbnail_does_not_change_a_later_slide_or_its_zoom() {
    let (mut engine, _, settings) = ricoh(768);
    engine.set_depth("photo", Some(DepthMap::synthetic(192, 128).into()));
    let render = |engine: &mut Engine, edge, window: Option<[u32; 4]>| {
        let view = json!({
            "maxW": edge, "maxH": edge, "window": window, "applyCrop": true,
            "stages": if window.is_some() { "loupe-zoom" } else { "loupe" },
            "film": {"physical": {"stock": "ektachrome100", "outputMode": "noritsu"}}
        });
        engine.render("photo", &settings, &view.to_string()).unwrap().rgba
    };
    let window = Some([165, 115, 112, 84]);
    let zoom = render(&mut engine, 768, window);
    engine.forget_views("photo");
    let small = render(&mut engine, 80, None);
    let after_small = render(&mut engine, 768, window);
    assert!(zoom == after_small, "the thumbnail changed the metering of the zoom");
    engine.forget_views("photo");
    let large = render(&mut engine, 512, None);
    assert!(small == render(&mut engine, 80, None), "the large preview changed the thumbnail");
    assert!(large == render(&mut engine, 512, None), "the thumbnail changed the large preview");
}
