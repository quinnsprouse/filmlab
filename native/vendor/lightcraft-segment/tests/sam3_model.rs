use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use candle_core::{DType, Device};
use lightcraft_segment::remote::{Cached, Client, Operation, Request, Response};
use lightcraft_segment::{Click, Error, MASK_SIDE, Sam3, best_device, is_model_dir};

const WIDTH: usize = 672;
const HEIGHT: usize = 504;

fn model_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("SAM3_MODEL_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support/Filmlab/Models/sam3")))?;
    is_model_dir(&dir).then_some(dir)
}

fn landscape() -> Vec<u8> {
    scene(0.0)
}

fn scene(shift: f32) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(WIDTH * HEIGHT * 3);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let (fx, fy) = (x as f32 / WIDTH as f32, y as f32 / HEIGHT as f32);
            let ball = (fx - 0.62).powi(2) + ((fy - 0.72) * 0.75).powi(2) < 0.012;
            let pixel = if ball {
                [200.0, 30.0, 25.0]
            } else if fy < 0.55 {
                [70.0 + 90.0 * fy + shift, 130.0 + 80.0 * fy, 235.0]
            } else {
                [60.0 + 20.0 * (fx * 40.0).sin(), 120.0 + 25.0 * (fy * 60.0).cos(), 50.0]
            };
            rgb.extend(pixel.map(|v| v.clamp(0.0, 255.0) as u8));
        }
    }
    rgb
}

fn iou(a: &[f32], b: &[f32]) -> f32 {
    let (mut both, mut either) = (0usize, 0usize);
    for (x, y) in a.iter().zip(b) {
        both += usize::from(*x > 0.0 && *y > 0.0);
        either += usize::from(*x > 0.0 || *y > 0.0);
    }
    if either == 0 { 1.0 } else { both as f32 / either as f32 }
}

fn levels_as_logits(levels: &[u8]) -> Vec<f32> {
    levels.iter().map(|&v| f32::from(v) - 127.5).collect()
}

struct Answers {
    sky: Option<(f32, Vec<f32>)>,
    ball: Vec<f32>,
    hover: Vec<u8>,
}

fn answers(dir: &std::path::Path, dtype: DType) -> Answers {
    let mut model = Sam3::load_in(dir, best_device(), dtype).unwrap();
    let mut enc = model.encode(&landscape(), WIDTH, HEIGHT).unwrap();
    let sky = model.segment_text(&mut enc, "sky", 0.5).unwrap().map(|p| (p.score, p.logits));
    let ball = model.segment_clicks(&mut enc, &[Click { x: 0.62, y: 0.72, positive: true }]).unwrap().logits;
    let hover = model.hover_mask(&mut enc, 0.62, 0.72).unwrap();
    Answers { sky, ball, hover }
}

#[test]
fn half_precision_heads_find_what_full_precision_finds() {
    let Some(dir) = model_dir() else { return };
    if !best_device().is_metal() {
        return;
    }
    let half = answers(&dir, DType::F16);
    let full = answers(&dir, DType::F32);
    let ((half_score, half_sky), (full_score, full_sky)) = (half.sky.clone().unwrap(), full.sky.clone().unwrap());
    assert!((half_score - full_score).abs() < 0.02, "sky score {half_score} vs {full_score}");
    assert!(iou(&half_sky, &full_sky) > 0.99, "sky mask IoU {}", iou(&half_sky, &full_sky));
    assert_eq!(half.ball.len(), MASK_SIDE * MASK_SIDE);
    assert!(iou(&half.ball, &full.ball) > 0.99, "click mask IoU {}", iou(&half.ball, &full.ball));
    for answer in [&half, &full] {
        assert_eq!(answer.hover.len(), MASK_SIDE * MASK_SIDE);
        let hover = levels_as_logits(&answer.hover);
        assert!(iou(&hover, &answer.ball) > 0.995, "hover mask IoU {}", iou(&hover, &answer.ball));
    }
}

#[test]
fn a_worker_answers_a_known_photo_key_without_its_image() {
    let Some(dir) = model_dir() else { return };
    if !best_device().is_metal() {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    std::thread::spawn(move || lightcraft_segment::remote::serve(address, &dir, best_device(), Duration::from_secs(60)));
    let mut client = (0..200).find_map(|_| Client::connect(&address.to_string()).ok().or_else(|| { std::thread::sleep(Duration::from_millis(10)); None })).unwrap();
    let (first, second) = (0x5A3_7E57_0000_0001, 0x5A3_7E57_0000_0002);
    let click = || Operation::Clicks(vec![[0.62, 0.72, 1.0]]);
    let mask = |response: Response| match response {
        Response::Mask(Some(logits)) => logits,
        _ => Vec::new(),
    };
    assert!(!client.has_embedding(0x5A3_7E57_0000_0003).unwrap());
    assert_eq!(client.hover_point(0x5A3_7E57_0000_0003, [0.5, 0.5]).unwrap(), Cached::NeedsImage);
    let sent = mask(client.request_response(&Request { width: WIDTH, height: HEIGHT, temporary: false, operation: click().keyed(first) }, &landscape()).unwrap());
    client.request_response(&Request { width: WIDTH, height: HEIGHT, temporary: false, operation: click().keyed(second) }, &scene(40.0)).unwrap();
    assert!(client.has_embedding(first).unwrap() && client.has_embedding(second).unwrap());
    let Cached::Ready(remembered) = client.request_cached(first, click()).unwrap() else { panic!("the first photo was forgotten") };
    assert_eq!(mask(remembered), sent);
    let Cached::Ready(hover) = client.hover_point(first, [0.62, 0.72]).unwrap() else { panic!("hover needed the image") };
    assert!(iou(&levels_as_logits(&hover), &sent) > 0.995);
}

#[test]
fn a_stored_embedding_answers_like_a_fresh_one() {
    let Some(dir) = model_dir() else { return };
    let mut model = Sam3::load(&dir).unwrap();
    let mut fresh = model.encode(&landscape(), WIDTH, HEIGHT).unwrap();
    let stored = fresh.backbone().to_device(&Device::Cpu).unwrap();
    let mut restored = model.encoded_from_backbone(stored).unwrap();
    let click = [Click { x: 0.62, y: 0.72, positive: true }];
    let a = model.segment_clicks(&mut fresh, &click).unwrap();
    let b = model.segment_clicks(&mut restored, &click).unwrap();
    assert_eq!(a.logits, b.logits);
    let wrong = fresh.backbone().to_dtype(if model.dtype() == DType::F16 { DType::F32 } else { DType::F16 }).unwrap();
    assert!(model.encoded_from_backbone(wrong).is_err());
}

#[test]
fn cancelling_an_encode_stops_it_between_layers() {
    let Some(dir) = model_dir() else { return };
    let model = Sam3::load(&dir).unwrap();
    let rgb = landscape();
    let warm = Instant::now();
    model.encode(&rgb, WIDTH, HEIGHT).unwrap();
    let full = warm.elapsed();
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let outcome = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(full / 4);
            cancel.store(true, Ordering::Release);
        });
        model.encode_cancellable(&rgb, WIDTH, HEIGHT, &cancel)
    });
    let took = started.elapsed();
    assert!(matches!(outcome, Err(Error::Cancelled)), "{:?}", outcome.err());
    assert!(took < full / 4 + full / 8 + Duration::from_millis(100), "cancel took {took:?} of a {full:?} encode");
    let again = AtomicBool::new(false);
    assert!(model.encode_cancellable(&rgb, WIDTH, HEIGHT, &again).is_ok());
}

#[test]
fn a_stored_prompt_answers_without_loading_the_text_encoder() {
    let Some(dir) = model_dir() else { return };
    let cache = std::env::temp_dir().join(format!("lc-sam3-text-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    let rgb = landscape();
    let mut first = Sam3::load(&dir).unwrap();
    first.set_text_cache_dir(Some(cache.clone()));
    let mut enc = first.encode(&rgb, WIDTH, HEIGHT).unwrap();
    let encoded = first.segment_text(&mut enc, "sky", 0.5).unwrap().unwrap();
    assert!(first.text_encoder_loaded());
    let backbone = enc.backbone().to_device(&Device::Cpu).unwrap();
    drop(first);

    let mut second = Sam3::load(&dir).unwrap();
    second.set_text_cache_dir(Some(cache.clone()));
    let mut enc = second.encoded_from_backbone(backbone).unwrap();
    let stored = second.segment_text(&mut enc, "  Sky ", 0.5).unwrap().unwrap();
    assert!(!second.text_encoder_loaded(), "a stored prompt loaded CLIP");
    assert_eq!(stored.logits, encoded.logits);
    assert_eq!(stored.score, encoded.score);
    let _ = std::fs::remove_dir_all(cache);
}
