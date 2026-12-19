use filmlab_engine::darkroom::meter::{MeterSpec, PrintMeter, SemanticSamples};
use filmlab_engine::darkroom::{
    Darkroom, DepthField, DepthMap, PhysicalRequest, SceneSemantics, SemanticKind, SemanticPlane, TIER_EMBEDDED, TIER_SAM3, TIER_VISION,
};
use filmlab_engine::film::{Light, Scene};
use filmlab_engine::texture::Region;

fn make_scene(w: usize, h: usize) -> Scene {
    let mut rgb = vec![[0.18f32, 0.18, 0.18]; w * h];
    for j in 0..h {
        let v = j as f32 / h.max(1) as f32;
        for i in 0..w {
            let u = i as f32 / w.max(1) as f32;
            let idx = j * w + i;
            if v < 0.30 {
                rgb[idx] = [0.65, 0.78, 0.96];
            } else if (u - 0.52).hypot((v - 0.50) * 1.1) < 0.14 {
                rgb[idx] = [0.11, 0.08, 0.06];
            } else {
                rgb[idx] = [0.16, 0.24, 0.12];
            }
        }
    }
    Scene::from_rgb(w, h, rgb)
}

#[test]
fn empty_semantics_is_bit_identical_to_none() {
    let (w, h) = (128, 96);
    let scene = make_scene(w, h);
    let depth = DepthMap::synthetic(w, h);
    let otn = [1.0 / w as f64, 0.0, 0.0, 0.0, 1.0 / h as f64, 0.0];
    let empty = SceneSemantics::new(w, h, Vec::new(), Vec::new(), Vec::new(), TIER_VISION);
    let a = DepthField::build_with_semantics(&scene, &depth, None, otn).unwrap();
    let b = DepthField::build_with_semantics(&scene, &depth, Some(&empty), otn).unwrap();
    assert_eq!(a.scene_maps, b.scene_maps);
    assert_eq!(a.print_maps, b.print_maps);
    assert_eq!(a.subject_weight, b.subject_weight);

    let req = PhysicalRequest::default();
    let da = Darkroom::for_scene_with_context(req, Light::default(), &scene, Some(a.into()), None, [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let db = Darkroom::for_scene_with_context(req, Light::default(), &scene, Some(b.into()), Some(empty.into()), [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    let ta = da.textured_on_cpu(&scene, Region::whole(w, h));
    let tb = db.textured_on_cpu(&scene, Region::whole(w, h));
    assert_eq!(da.scan(&ta), db.scan(&tb));
}

#[test]
fn face_meter_lifts_backlit_face_within_bounds_and_respects_silhouettes() {
    let n = 480;
    let mut stops = vec![0.0f64; n];
    let colour = vec![[0.0f32, 0.0, 0.0]; n];
    let weights = vec![1.0f64; n];
    let mut face = vec![0.0f32; n];
    let mut skin = vec![0.0f32; n];
    let tile: Vec<u8> = (0..n).map(|i| (i % 24) as u8).collect();
    for i in 0..n {
        if i < 120 {
            stops[i] = -1.2 + (i as f64 / 120.0) * 0.4;
            face[i] = 1.0;
            skin[i] = 1.0;
        } else {
            stops[i] = -0.2 + ((i - 120) as f64 / 360.0) * 1.4;
        }
    }
    let sem = SemanticSamples { face: face.clone(), skin: skin.clone(), subject: face.clone(), sky: vec![0.0; n], foliage: vec![0.0; n], tile: tile.clone() };
    let spec = MeterSpec { channels: 3, balance_keep: 0.35, headroom_stops: 3.0, is_reversal: false };
    let legacy = PrintMeter::measure(&stops, &colour, &weights, 3, 0.35, 3.0, false);
    let backlit = PrintMeter::measure_with_semantics(&stops, &colour, &weights, Some(&sem), spec);
    let lift = backlit.auto_ev - legacy.auto_ev;
    assert!(lift > 0.02 && lift <= 0.28 + 1e-5, "backlit lift out of bounds: {lift}");

    let mut sil_stops = vec![0.0f64; n];
    for (i, s) in sil_stops.iter_mut().enumerate() {
        *s = if i < 120 { -3.2 } else { 0.4 + ((i - 120) as f64 / 360.0) * 1.2 };
    }
    let sil_legacy = PrintMeter::measure(&sil_stops, &colour, &weights, 3, 0.35, 3.0, false);
    let sil_sem = PrintMeter::measure_with_semantics(&sil_stops, &colour, &weights, Some(&sem), spec);
    let sil_lift = sil_sem.auto_ev - sil_legacy.auto_ev;
    assert!(sil_lift < 0.08, "intentional silhouette should stay dark, got lift {sil_lift}");
}

#[test]
fn neutral_seeking_excludes_foliage_and_caps_cmy_delta() {
    let n = 1200;
    let stops: Vec<f64> = (0..n).map(|i| -0.6 + (i as f64 / n as f64) * 1.2).collect();
    let weights = vec![1.0f64; n];
    let mut colour = vec![[0.0f32; 3]; n];
    let mut foliage = vec![0.0f32; n];
    let tile: Vec<u8> = (0..n).map(|i| (i % 24) as u8).collect();
    for i in 0..n {
        if i % 3 != 0 {
            colour[i] = [-0.015, 0.030, -0.015];
            foliage[i] = 1.0;
        } else {
            colour[i] = [0.035, 0.0, -0.035];
        }
    }
    let sem = SemanticSamples { face: vec![0.0; n], skin: vec![0.0; n], subject: vec![0.0; n], sky: vec![0.0; n], foliage, tile };
    let spec = MeterSpec { channels: 3, balance_keep: 0.25, headroom_stops: 3.0, is_reversal: false };
    let legacy = PrintMeter::measure(&stops, &colour, &weights, 3, 0.25, 3.0, false);
    let guided = PrintMeter::measure_with_semantics(&stops, &colour, &weights, Some(&sem), spec);
    let max_delta = (0..3).map(|c| (guided.auto_balance[c] - legacy.auto_balance[c]).abs()).fold(0.0f32, f32::max);
    assert!(max_delta > 0.002 && max_delta <= 0.025 + 1e-5, "cmy delta out of bounds: {max_delta}");
    assert!(guided.auto_balance[1] > legacy.auto_balance[1], "excluding green foliage should reduce magenta push");
}

#[test]
fn merge_prefers_higher_tier_planes_and_keeps_faces() {
    let (w, h) = (32, 24);
    let v = SceneSemantics::synthetic(w, h);
    let mut emb_sky = vec![0u8; w * h];
    emb_sky[..w * 8].fill(255);
    let e = SceneSemantics::new(
        w,
        h,
        vec![SemanticPlane { kind: SemanticKind::Sky, tier: TIER_EMBEDDED, reliability: 0.98, alpha: emb_sky }],
        Vec::new(),
        Vec::new(),
        TIER_EMBEDDED,
    );
    let merged = v.merged(&e);
    assert_eq!(merged.tiers, TIER_VISION | TIER_SAM3 | TIER_EMBEDDED);
    assert_eq!(merged.plane(SemanticKind::Sky).unwrap().tier, TIER_EMBEDDED);
    assert_eq!(merged.faces.len(), 1);
    assert!(!merged.to_mattes().is_empty());
}

#[test]
fn seg_mask_refine_snaps_coarse_edge_to_color_boundary() {
    use lightcraft_engine::develop::{DevelopSettings, Mask, MaskComponent, MaskOp, MaskShape, SegMask};
    use lightcraft_engine::pipeline::geometry::Frame;
    use lightcraft_engine::pipeline::masks::evaluate_one;
    use lightcraft_raster::{Plane, Rgb32f};

    let (w, h) = (160, 120);
    let mut img = Rgb32f::new(w, h);
    let mut log_l = Plane::new(w, h);
    for y in 0..h {
        let is_sky = y < 60;
        let rgb = if is_sky { [0.55f32, 0.72, 0.96] } else { [0.08, 0.14, 0.06] };
        let lum = (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]).max(1e-6).log2();
        for x in 0..w {
            let idx = y * w + x;
            img.data[idx] = rgb;
            log_l.data[idx] = lum;
        }
    }
    let side = 32usize;
    let mut logits = vec![-6.0f32; side * side];
    for y in 0..side {
        if y < 14 {
            for x in 0..side {
                logits[y * side + x] = 6.0;
            }
        }
    }
    let seg = SegMask::from_logits(side, &logits);
    let mut mask = Mask {
        id: 1,
        components: vec![MaskComponent {
            name: None,
            op: MaskOp::Add,
            invert: false,
            shape: MaskShape::Prompt { text: "sky".into(), seg: Some(seg), detail: Vec::new(), edge: 0.0 },
        }],
        refine: 0.0,
        ..Default::default()
    };
    let settings = DevelopSettings::default();
    let frame = Frame::new(w, h, &settings, false);
    let raw = evaluate_one(&mask, &frame, w, h, &img, &log_l, 0.0, None);
    mask.refine = 65.0;
    let refined = evaluate_one(&mask, &frame, w, h, &img, &log_l, 0.0, None);

    let iou = |p: &Plane| -> f32 {
        let (mut inter, mut union) = (0usize, 0usize);
        for y in 0..h {
            let gt = y < 60;
            for x in 0..w {
                let pred = p.data[y * w + x] >= 0.5;
                if pred && gt {
                    inter += 1;
                }
                if pred || gt {
                    union += 1;
                }
            }
        }
        inter as f32 / union.max(1) as f32
    };
    let raw_iou = iou(&raw);
    let ref_iou = iou(&refined);
    assert!(ref_iou > raw_iou + 0.08, "refined IoU {ref_iou:.3} should beat raw IoU {raw_iou:.3}");
    assert!(ref_iou > 0.96, "refined IoU should snap tightly to edge, got {ref_iou:.3}");
    assert!(refined.data[10 * w + 80] > 0.99, "solid interior must stay solid");
    assert!(refined.data[105 * w + 80] < 0.01, "solid background must stay empty");
}

fn prompt_mask(seg: lightcraft_engine::develop::SegMask, edge: f64, refine: f64) -> lightcraft_engine::develop::Mask {
    use lightcraft_engine::develop::{Mask, MaskComponent, MaskOp, MaskShape};
    Mask {
        id: 1,
        components: vec![MaskComponent {
            name: None,
            op: MaskOp::Add,
            invert: false,
            shape: MaskShape::Prompt { text: "sky".into(), seg: Some(seg), detail: Vec::new(), edge },
        }],
        refine,
        ..Default::default()
    }
}

fn scene_of(w: usize, h: usize, inside: impl Fn(usize, usize) -> bool) -> (lightcraft_raster::Rgb32f, lightcraft_raster::Plane) {
    let mut img = lightcraft_raster::Rgb32f::new(w, h);
    let mut log_l = lightcraft_raster::Plane::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let rgb = if inside(x, y) { [0.55f32, 0.72, 0.96] } else { [0.08, 0.14, 0.06] };
            img.data[y * w + x] = rgb;
            log_l.data[y * w + x] = (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]).max(1e-6).log2();
        }
    }
    (img, log_l)
}

fn iou(p: &lightcraft_raster::Plane, inside: impl Fn(usize, usize) -> bool) -> f32 {
    let (mut inter, mut union) = (0usize, 0usize);
    for y in 0..p.height {
        for x in 0..p.width {
            let (pred, gt) = (p.data[y * p.width + x] >= 0.5, inside(x, y));
            inter += usize::from(pred && gt);
            union += usize::from(pred || gt);
        }
    }
    inter as f32 / union.max(1) as f32
}

fn soft_pixels(p: &lightcraft_raster::Plane) -> usize {
    p.data.iter().filter(|&&v| v > 0.05 && v < 0.95).count()
}

#[test]
fn tiled_seg_refine_snaps_seamlessly_across_tiles_and_feathers_after() {
    use lightcraft_engine::develop::{DevelopSettings, SegMask};
    use lightcraft_engine::pipeline::geometry::Frame;
    use lightcraft_engine::pipeline::masks::evaluate_one;

    let (w, h) = (640usize, 480usize);
    let edge_y = |x: usize| 250.0 + 40.0 * (x as f32 * std::f32::consts::TAU / w as f32).sin();
    let sky = |x: usize, y: usize| (y as f32) < edge_y(x);
    let (img, log_l) = scene_of(w, h, sky);
    let side = 32usize;
    let logits: Vec<f32> = (0..side * side)
        .map(|i| {
            let (gx, gy) = ((i % side) as f32 + 0.5, (i / side) as f32 + 0.5);
            let (x, y) = (gx / side as f32 * w as f32, gy / side as f32 * h as f32);
            ((edge_y(x as usize) - 6.0 - y) / 3.0).clamp(-8.0, 8.0)
        })
        .collect();
    let seg = SegMask::from_logits(side, &logits);
    let frame = Frame::new(w, h, &DevelopSettings::default(), false);
    let eval = |edge: f64, refine: f64| evaluate_one(&prompt_mask(seg.clone(), edge, refine), &frame, w, h, &img, &log_l, 0.0, None);

    let raw = eval(0.0, 0.0);
    let refined = eval(0.0, 65.0);
    let wrong = |p: &lightcraft_raster::Plane| (0..w * h).filter(|&i| (p.data[i] >= 0.5) != sky(i % w, i / w)).count();
    let (raw_wrong, ref_wrong) = (wrong(&raw), wrong(&refined));
    assert!(ref_wrong * 3 < raw_wrong, "refine should fix most of the offset edge: {ref_wrong} wrong pixels vs {raw_wrong} raw");
    let ref_iou = iou(&refined, sky);
    assert!(ref_iou > 0.96, "tiled refine should snap to the curved edge, got {ref_iou:.3}");
    assert!(refined.data[20 * w + 320] > 0.99, "solid interior must stay solid");
    assert!(refined.data[460 * w + 320] < 0.01, "solid background must stay empty");

    let at = |x: usize, y: usize| refined.data[y * w + x];
    let y = 255;
    for x in (0..w).filter(|&x| (edge_y(x) - 256.0).abs() > 3.0) {
        let seam = (at(x, y + 1) - at(x, y)).abs();
        let near = (at(x, y) - at(x, y - 1)).abs().max((at(x, y + 2) - at(x, y + 1)).abs());
        assert!(seam <= 1.5 * near + 0.02, "row seam at ({x}, {y}): jump {seam:.4} vs neighbours {near:.4}");
    }
    for y in 0..h {
        for x in [255usize, 511] {
            let seam = (at(x + 1, y) - at(x, y)).abs();
            let near = (at(x, y) - at(x - 1, y)).abs().max((at(x + 2, y) - at(x + 1, y)).abs());
            assert!(seam <= 1.5 * near + 0.02, "column seam at ({x}, {y}): jump {seam:.4} vs neighbours {near:.4}");
        }
    }

    let feathered = eval(60.0, 65.0);
    assert!(soft_pixels(&feathered) > 2 * soft_pixels(&refined), "Edge > 0 should feather the refined edge");
    let fea_iou = iou(&feathered, sky);
    assert!(fea_iou > 0.95, "feathering after Refine should keep the snapped contour, got {fea_iou:.3}");

    let choked = eval(-60.0, 0.0);
    let area = |p: &lightcraft_raster::Plane| p.data.iter().filter(|&&v| v >= 0.5).count();
    assert!(area(&choked) < area(&raw), "Edge < 0 should pull the contour inward");
    assert!(soft_pixels(&choked) <= soft_pixels(&raw), "Edge < 0 should not soften the transition");
}

#[test]
fn depth_range_separates_foreground_from_background() {
    use std::sync::Arc;

    use lightcraft_engine::develop::{DevelopSettings, Mask, MaskComponent, MaskOp, MaskShape};
    use lightcraft_engine::pipeline::geometry::Frame;
    use lightcraft_engine::pipeline::masks::{Mattes, evaluate_one};
    use lightcraft_raster::Image;

    let (w, h) = (480usize, 360usize);
    let near = |x: f32, y: f32| (x - 0.5).hypot((y - 0.55) * 0.75) < 0.22;
    let near_px = |x: usize, y: usize| near((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
    let (img, log_l) = scene_of(w, h, near_px);
    let (dw, dh) = (160usize, 120usize);
    let depth: Vec<f32> =
        (0..dw * dh).map(|i| if near(((i % dw) as f32 + 0.5) / dw as f32, ((i / dw) as f32 + 0.5) / dh as f32) { 0.2 } else { 0.8 }).collect();
    let mattes = Mattes::default().with_depth(Arc::new(Image { width: dw, height: dh, data: depth }));
    assert!(!mattes.is_empty());
    assert_ne!(mattes.revision(), Mattes::default().revision());

    let range = |lo: f64, hi: f64| Mask {
        id: 1,
        components: vec![MaskComponent { name: None, op: MaskOp::Add, invert: false, shape: MaskShape::DepthRange { lo, hi, feather: 0.1 } }],
        ..Default::default()
    };
    let frame = Frame::new(w, h, &DevelopSettings::default(), false);
    let fg = evaluate_one(&range(0.0, 0.35), &frame, w, h, &img, &log_l, 0.0, Some(&mattes));
    let bg = evaluate_one(&range(0.65, 1.0), &frame, w, h, &img, &log_l, 0.0, Some(&mattes));

    let fg_iou = iou(&fg, near_px);
    let bg_iou = iou(&bg, |x, y| !near_px(x, y));
    assert!(fg_iou > 0.97, "near range should select the foreground, IoU {fg_iou:.3}");
    assert!(bg_iou > 0.97, "far range should select the background, IoU {bg_iou:.3}");
    assert!(fg.data[(h / 2 + 20) * w + w / 2] > 0.99 && fg.data[10 * w + 10] < 0.01);
    assert!(bg.data[(h / 2 + 20) * w + w / 2] < 0.01 && bg.data[10 * w + 10] > 0.99);
    let overlap = fg.data.iter().zip(&bg.data).filter(|&(a, b)| *a > 0.5 && *b > 0.5).count();
    assert_eq!(overlap, 0, "near and far ranges must not overlap");

    let without = evaluate_one(&range(0.0, 0.35), &frame, w, h, &img, &log_l, 0.0, None);
    assert!(without.data.iter().all(|&v| v == 0.0), "no depth attached selects nothing");
}

#[test]
fn equal_size_files_with_a_local_edit_do_not_share_depth() {
    use filmlab_engine::core::{Engine, probe};

    let photo = |level: u8| {
        let mut pixels = vec![140; 128 * 128 * 3];
        pixels[1200..1212].fill(level);
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 128, 128);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_compression(png::Compression::NoCompression);
        encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
        bytes
    };
    let first = photo(40);
    let second = photo(220);
    assert_eq!(first.len(), second.len());
    let probed: serde_json::Value = serde_json::from_str(&probe("photo.png", &first).unwrap()).unwrap();
    let facts = probed["facts"].to_string();
    let mut engine = Engine::new();
    engine.load("slot", &facts, &first, 0).unwrap();
    engine.set_depth("slot", Some(DepthMap::synthetic(64, 64).into()));
    engine.load("slot", &facts, &second, 0).unwrap();
    assert!(engine.depth("slot").is_none());
}

#[test]
fn a_hidden_depth_mask_does_not_need_a_map_and_restores_the_original_pixels() {
    use filmlab_engine::core::{DevelopSettings, Engine, has_depth_range, probe};
    use serde_json::{Value, json};

    let bytes = include_bytes!("fixtures/lightcraft-golden.png");
    let facts = serde_json::from_str::<Value>(&probe("photo.png", bytes).unwrap()).unwrap()["facts"].to_string();
    let mut engine = Engine::new();
    engine.load("photo", &facts, bytes, 192).unwrap();
    let view = json!({"maxW": 128, "maxH": 128, "stages": "loupe"}).to_string();
    let mut settings: DevelopSettings = serde_json::from_value(json!({"masks": [{
        "id": 1,
        "components": [{"shape": {"kind": "depthRange", "lo": 0.0, "hi": 0.45, "feather": 0.1}}],
        "adjust": {"exposure": 1.5}
    }]})).unwrap();
    let render = |engine: &mut Engine, settings: &DevelopSettings| {
        engine.render("photo", &serde_json::to_string(settings).unwrap(), &view).unwrap().rgba
    };
    let reference = render(&mut engine, &DevelopSettings::default());
    assert!(has_depth_range(&settings));
    let depth = DepthMap::synthetic(96, 64);
    engine.set_depth("photo", Some(depth.clone().with_relative_scale().into()));
    let masked = render(&mut engine, &settings);
    assert!(masked != reference);
    settings.masks[0].visible = false;
    assert!(!has_depth_range(&settings));
    assert!(render(&mut engine, &settings) == reference);
    engine.set_depth("photo", Some(depth.into()));
    settings.masks[0].visible = true;
    assert!(render(&mut engine, &settings) == masked);
}

#[test]
fn masks_follow_the_photo_when_a_source_key_is_reused() {
    use filmlab_engine::core::{Engine, PhotoState, decode, probe};
    use serde_json::{Value, json};

    let bytes = include_bytes!("fixtures/lightcraft-golden.png");
    let facts = |bytes: &[u8]| {
        let probed: Value = serde_json::from_str(&probe("photo.png", bytes).unwrap()).unwrap();
        probed["facts"].to_string()
    };
    let original = facts(bytes);
    let full = decode(&original, bytes, 0).unwrap();
    let settings = json!({"masks": [
        {"id": 1, "components": [{"shape": {"kind": "depthRange", "lo": 0.0, "hi": 0.45, "feather": 0.1}}], "adjust": {"exposure": 1.5}},
        {"id": 2, "components": [{"shape": {"kind": "sky"}}], "adjust": {"exposure": -1.0}}
    ]}).to_string();
    let view = json!({"maxW": 96, "maxH": 96, "stages": "loupe", "film": {
        "physical": {"stock": "trix400", "autoPrint": false, "depthSculpt": 0.0}
    }}).to_string();
    let render = |engine: &mut Engine| engine.render("slot", &settings, &view).unwrap().rgba;
    let attach = |engine: &mut Engine| {
        engine.set_depth("slot", Some(DepthMap::synthetic(96, 64).into()));
        engine.set_semantics("slot", Some(SceneSemantics::synthetic(96, 64).into()));
    };

    let mut engine = Engine::new();
    engine.insert("slot", full.clone());
    let without_maps = render(&mut engine);
    attach(&mut engine);
    let masked = render(&mut engine);
    assert!(masked != without_maps);

    engine.load("slot", &original, bytes, 192).unwrap();
    assert_eq!(engine.decoded("slot").unwrap().requested_edge(), 192);
    assert_eq!(render(&mut engine).len(), masked.len());
    let captures = engine.scene_captures();
    engine.insert("slot", full.clone());
    assert_eq!(engine.decoded("slot").unwrap().requested_edge(), 0);
    assert!(render(&mut engine) == masked, "the full decode lost the preview's masks");
    assert!(engine.scene_captures() > captures, "the full decode reused the preview's pixels");

    engine.release("slot");
    engine.insert("slot", full);
    assert!(render(&mut engine) == without_maps, "a released depth plane changed the next render");

    let state = serde_json::to_string(&PhotoState::default()).unwrap();
    let options = json!({"format": "png", "resize": {"mode": "longEdge", "value": 192}}).to_string();
    let replacement = engine.export("slot", &original, &state, &options, "null").unwrap();
    attach(&mut engine);
    engine.load_vec("slot", &facts(&replacement), replacement, 0).unwrap();
    assert!(engine.depth("slot").is_none());
    assert!(engine.semantics("slot").is_none());
    assert!(engine.original("slot").is_some());
}

#[test]
fn auto_print_limits_face_chroma_shift_before_manual_print_adjustments() {
    use filmlab_engine::darkroom::spectral::mul3_f32;
    let (w, h) = (192, 64);
    let skin = [0.38, 0.23, 0.16];
    let mut masks = SceneSemantics::synthetic(w, h);
    masks.faces[0].box_norm = [0.4, 0.2, 0.2, 0.6];
    let mut foliage = vec![0; w * h];
    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let gain = 0.7 + (y % 16) as f32 / 24.0;
            let rgb = if (75..117).contains(&x) && (10..54).contains(&y) {
                skin
            } else if x % 3 == 0 {
                [0.27, 0.19, 0.15].map(|v| v * gain)
            } else {
                foliage[y * w + x] = 255;
                [0.14, 0.20, 0.14].map(|v| v * gain)
            };
            pixels.push(rgb);
        }
    }
    masks.planes = vec![SemanticPlane { kind: SemanticKind::Foliage, tier: TIER_VISION, reliability: 1.0, alpha: foliage }];
    let scene = Scene::from_rgb(w, h, pixels);
    let mut dark = Darkroom::new(PhysicalRequest::default(), Light::default(), 0.0);
    let negative = dark.textured_on_cpu(&scene, Region::whole(w, h));
    let base = dark.scan(&negative).unwrap();
    dark.semantics = Some(masks.into());
    let guided = dark.scan(&negative).unwrap();
    let chroma = |balance| {
        let meter = PrintMeter { auto_balance: balance, ..guided };
        let [x, y, z] = dark.point_xyz_to_outputs(mul3_f32(dark.to_xyz, skin), meter).0;
        [500.0 * ((x / 0.95047).cbrt() - y.cbrt()), 200.0 * (y.cbrt() - (z / 1.08883).cbrt())]
    };
    let [a, b] = chroma(base.auto_balance);
    let [new_a, new_b] = chroma(guided.auto_balance);
    let shift = (new_a - a).hypot(new_b - b);
    assert!(shift > 0.1 && shift <= 2.0, "face chroma shift {shift} with {base:?} -> {guided:?}");

    dark.request.enlarger_ev = 2.5;
    dark.request.enlarger_cmy = [12.0, 0.0, 8.0];
    dark.request.paper_grade = 1.5;
    assert_eq!(guided, dark.scan(&negative).unwrap());
}
