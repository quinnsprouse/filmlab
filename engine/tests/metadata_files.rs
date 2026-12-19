use std::path::{Path, PathBuf};

use filmlab_engine::core::{Engine, embedded_semantics, embedded_semantics_of_file, focal_length_35mm, focal_length_35mm_of_file, probe, probe_of_file};
use filmlab_engine::darkroom::SceneSemantics;
use lightcraft_tiff::tags::{self as t, photometric};
use lightcraft_tiff::writer::{IfdBuilder, ImageData, TiffWriter};
use lightcraft_tiff::{ByteOrder, Value};
use serde_json::json;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn scratch_file(name: &str, bytes: &[u8]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("filmlab-metadata-files-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn mask_ifd(w: u32, h: u32, name: &str, px: Vec<u8>) -> IfdBuilder {
    let mut m = IfdBuilder::new();
    m.set(t::NEW_SUBFILE_TYPE, Value::Long(vec![t::SUBFILE_SEMANTIC_MASK]));
    m.set(t::IMAGE_WIDTH, Value::Long(vec![w]));
    m.set(t::IMAGE_LENGTH, Value::Long(vec![h]));
    m.set(t::BITS_PER_SAMPLE, Value::Short(vec![8]));
    m.set(t::SAMPLES_PER_PIXEL, Value::Short(vec![1]));
    m.set(t::PHOTOMETRIC, Value::Short(vec![photometric::MASK]));
    m.set(t::COMPRESSION, Value::Short(vec![1]));
    m.set(t::SEMANTIC_NAME, Value::Ascii(name.into()));
    m.set_image(ImageData::Strips { rows_per_strip: h, strips: vec![px] });
    m
}

fn photo_with_masks(order: ByteOrder, bigtiff: bool) -> Vec<u8> {
    let (w, h) = (1024u32, 768u32);
    let mut ifd0 = IfdBuilder::new();
    ifd0.set(t::IMAGE_WIDTH, Value::Long(vec![w]));
    ifd0.set(t::IMAGE_LENGTH, Value::Long(vec![h]));
    ifd0.set(t::BITS_PER_SAMPLE, Value::Short(vec![8, 8, 8]));
    ifd0.set(t::SAMPLES_PER_PIXEL, Value::Short(vec![3]));
    ifd0.set(t::PHOTOMETRIC, Value::Short(vec![2]));
    ifd0.set(t::COMPRESSION, Value::Short(vec![1]));
    ifd0.set(t::MAKE, Value::Ascii("Filmlab".into()));
    ifd0.set(t::MODEL, Value::Ascii("Skeleton Test Camera With A Long Name".into()));
    let pixels: Vec<u8> = (0..w * h * 3).map(|i| (i % 251) as u8).collect();
    ifd0.set_image(ImageData::Strips { rows_per_strip: h, strips: vec![pixels] });
    let mut exif = IfdBuilder::new();
    exif.set(t::FOCAL_LENGTH_35MM, Value::Short(vec![35]));
    ifd0.set_child(t::EXIF_IFD, exif);
    let sky: Vec<u8> = (0..32 * 24).map(|i| if i < 32 * 10 { 250 } else { (i % 7) as u8 }).collect();
    let skin: Vec<u8> = (0..32 * 24).map(|i| ((i * 13) % 256) as u8).collect();
    ifd0.add_sub_ifd(mask_ifd(32, 24, "sky", sky));
    ifd0.add_sub_ifd(mask_ifd(32, 24, "Skin", skin));
    TiffWriter::new(order, bigtiff).write(&[ifd0]).unwrap()
}

#[derive(Debug, PartialEq)]
struct Planes {
    width: usize,
    height: usize,
    kinds_and_alphas: Vec<(String, Vec<u8>)>,
}

fn planes(s: Option<SceneSemantics>) -> Option<Planes> {
    s.map(|s| Planes { width: s.width, height: s.height, kinds_and_alphas: s.planes.into_iter().map(|p| (format!("{:?}", p.kind), p.alpha)).collect() })
}

#[test]
fn file_helpers_match_whole_file_reads_on_a_real_raw() {
    let path = fixture(".cache/ricoh-gr3.dng");
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e} (run scripts/fixtures.sh)", path.display()));
    let whole = focal_length_35mm(&bytes);
    assert_eq!(whole, Some(28.0));
    assert_eq!(focal_length_35mm_of_file(&path).unwrap(), whole);
    assert!(embedded_semantics(&bytes).is_none());
    assert!(embedded_semantics_of_file(&path).unwrap().is_none());
}

#[test]
fn file_helpers_read_masks_and_exif_of_every_tiff_layout() {
    for (order, bigtiff) in [(ByteOrder::Little, false), (ByteOrder::Big, false), (ByteOrder::Little, true), (ByteOrder::Big, true)] {
        let bytes = photo_with_masks(order, bigtiff);
        let path = scratch_file(&format!("masks-{order:?}-{bigtiff}.tif"), &bytes);
        let whole = planes(embedded_semantics(&bytes));
        assert!(whole.as_ref().is_some_and(|p| p.kinds_and_alphas.len() == 2), "{order:?} bigtiff {bigtiff}");
        assert_eq!(planes(embedded_semantics_of_file(&path).unwrap()), whole, "{order:?} bigtiff {bigtiff}");
        assert_eq!(focal_length_35mm_of_file(&path).unwrap(), focal_length_35mm(&bytes), "{order:?} bigtiff {bigtiff}");
        assert_eq!(focal_length_35mm(&bytes), Some(35.0), "{order:?} bigtiff {bigtiff}");
    }
}

#[test]
fn file_helpers_read_other_containers_whole_and_survive_truncation() {
    let jpeg = scratch_file("plain.jpg", &[0xFF, 0xD8, 0xFF, 0xD9]);
    assert_eq!(focal_length_35mm_of_file(&jpeg).unwrap(), None);
    assert!(embedded_semantics_of_file(&jpeg).unwrap().is_none());
    let full = photo_with_masks(ByteOrder::Little, false);
    for cut in [4, 9, 64, full.len() / 3, full.len() - 5] {
        let path = scratch_file(&format!("cut-{cut}.tif"), &full[..cut]);
        assert_eq!(focal_length_35mm_of_file(&path).unwrap(), focal_length_35mm(&full[..cut]), "cut {cut}");
        assert_eq!(planes(embedded_semantics_of_file(&path).unwrap()), planes(embedded_semantics(&full[..cut])), "cut {cut}");
    }
    assert!(focal_length_35mm_of_file(Path::new("/nonexistent/filmlab.dng")).is_err());
}

fn whole_file_probe(path: &Path) -> Result<serde_json::Value, String> {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    probe(&name, &std::fs::read(path).unwrap()).map(|json| serde_json::from_str(&json).unwrap())
}

fn sparse_probe(path: &Path) -> Result<serde_json::Value, String> {
    probe_of_file(path).map(|json| serde_json::from_str(&json).unwrap())
}

fn assert_probes_agree(path: &Path) {
    assert_eq!(sparse_probe(path), whole_file_probe(path), "{}", path.display());
}

fn real_raw() -> (PathBuf, Vec<u8>) {
    let path = fixture(".cache/ricoh-gr3.dng");
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e} (run scripts/fixtures.sh)", path.display()));
    (path, bytes)
}

#[test]
fn sparse_probe_matches_the_whole_file_probe_of_a_real_raw() {
    let (path, bytes) = real_raw();
    let named = scratch_file("R0000001.DNG", &bytes);
    for p in [&path, &named] {
        assert_probes_agree(p);
        let probed = sparse_probe(p).unwrap();
        assert_eq!(probed["facts"]["kind"], json!("raw"));
        assert!(probed["facts"]["asShotWb"].is_array());
        assert!(probed["facts"]["meta"]["camera"].as_str().is_some_and(|c| c.contains("RICOH")));
    }
}

#[test]
fn sparse_probe_ignores_the_raw_samples_it_skips() {
    let (_, bytes) = real_raw();
    let mut scrambled = bytes.clone();
    let middle = bytes.len() / 4..bytes.len() * 3 / 4;
    for (i, b) in scrambled[middle].iter_mut().enumerate() {
        *b ^= (i % 251) as u8 | 1;
    }
    let original = scratch_file("original.dng", &bytes);
    let changed = scratch_file("original-scrambled.dng", &scrambled);
    let mut expected = whole_file_probe(&original).unwrap();
    let mut got = sparse_probe(&changed).unwrap();
    expected["facts"]["name"] = json!("");
    got["facts"]["name"] = json!("");
    assert_eq!(got, expected);
}

#[test]
fn sparse_probe_matches_the_whole_file_probe_of_jpeg_png_and_tiff() {
    let (_, raw) = real_raw();
    let probed: serde_json::Value = serde_json::from_str(&probe("R0000001.DNG", &raw).unwrap()).unwrap();
    let facts = probed["facts"].to_string();
    let state = json!({"settings": probed["defaults"], "rating": 3, "flag": "none", "label": null}).to_string();
    let mut engine = Engine::new();
    engine.load("photo", &facts, &raw, 512).unwrap();
    let options = json!({"format": "jpeg", "resize": {"mode": "longEdge", "value": 320}}).to_string();
    let jpeg = engine.export("photo", &facts, &state, &options, "null").unwrap();
    assert_probes_agree(&scratch_file("exported.jpg", &jpeg));
    assert_probes_agree(&fixture("lightcraft-golden.png"));
    for (order, bigtiff) in [(ByteOrder::Little, false), (ByteOrder::Big, false), (ByteOrder::Little, true), (ByteOrder::Big, true)] {
        assert_probes_agree(&scratch_file(&format!("probe-{order:?}-{bigtiff}.tif"), &photo_with_masks(order, bigtiff)));
    }
}

#[test]
fn sparse_probe_matches_the_whole_file_probe_of_damaged_files() {
    let (_, raw) = real_raw();
    for cut in [0, 3, 16, 200, 4_096, 70_000, 300_000, raw.len() / 2, raw.len() - 1] {
        assert_probes_agree(&scratch_file(&format!("cut-{cut}.dng"), &raw[..cut]));
    }
    assert_probes_agree(&scratch_file("noise.dng", &(0..100_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect::<Vec<_>>()));
    assert!(probe_of_file(Path::new("/nonexistent/filmlab.dng")).is_err());
}
