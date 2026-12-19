use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use filmlab_engine::core;
use serde_json::{Value, json};

use super::*;
use crate::film::{FilmSettings, PhysicalRequest};
use crate::stocks::{DEFAULT_NEGATIVE, DEFAULT_PRINT};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/.cache/ricoh-gr3.dng")
}

fn job_of_file(path: &Path, film: Option<&FilmSettings>) -> Job {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let bytes = std::fs::read(path).expect("scripts/fixtures.sh downloads the raw photo");
    let probed: Value = serde_json::from_str(&core::probe(&name, &bytes).expect("the fixture probes")).expect("probe JSON");
    let film = render_film(film);
    let defaults = Settings::parse(&probed["defaults"]).expect("defaults are settings");
    let state = json!({"settings": probed["defaults"], "rating": 0, "flag": "none", "label": null, "film": film});
    Job {
        name,
        stem: path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
        path: path.to_path_buf(),
        facts: probed["facts"].to_string(),
        settings: defaults.clone(),
        defaults,
        state: state.to_string(),
        film,
        loupe: None,
    }
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("filmlab-export-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a temporary folder");
    dir
}

fn small(format: Format, conflict: Conflict) -> Choices {
    Choices { format, long_edge: Some(480), conflict, ..Choices::default() }
}

type Reported = Vec<(String, Result<PathBuf, String>)>;

fn export(jobs: Vec<(String, Result<Job, String>)>, choices: Choices, dir: &Path, cancel: Arc<AtomicBool>) -> Reported {
    let mut reported = Vec::new();
    run_batch(jobs, choices, Some(dir.to_path_buf()), None, cancel, |id, _name, result| reported.push((id, result)));
    reported
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).expect("the export folder").flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    names.sort();
    names
}

fn decoded_size(path: &Path) -> (u32, u32) {
    let image = image::open(path).unwrap_or_else(|e| panic!("{} decodes: {e}", path.display()));
    (image.width(), image.height())
}

#[test]
fn a_single_print_from_the_loupe_matches_a_fresh_batch_decode() {
    let dir = folder("loupe");
    let physical = PhysicalRequest { auto_print: false, depth_sculpt: 0.0, ..PhysicalRequest::default() };
    let film = FilmSettings { physical: Some(physical), ..FilmSettings::default() };
    let job = job_of_file(&fixture(), Some(&film));
    let choices = small(Format::Png, Conflict::Unique);
    let bytes = std::fs::read(&job.path).expect("read the original");
    let pixels = core::decode_vec(&job.facts, bytes, max_edge(&job, &choices).unwrap()).expect("decode for the loupe");
    let mut engine = Engine::new();
    let single = export_one(&mut engine, &job, &choices, Some(&dir), Some(pixels)).expect("single print");
    assert!(!engine.has(KEY));
    let results = export(vec![(job.name.clone(), Ok(job))], choices, &dir, Arc::default());
    let batch = results[0].1.as_ref().expect("batch print");
    assert_ne!(&single, batch);
    let expected = image::open(batch).expect("decode batch print").to_rgb8();
    let actual = image::open(single).expect("decode single print").to_rgb8();
    assert_eq!(expected.width().max(expected.height()), 480);
    assert!(actual == expected, "reusing the loupe changed the print");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn a_batch_exports_every_photo_in_order_with_unique_names_and_reports_failures() {
    let dir = folder("batch");
    let photo = fixture();
    let jobs = vec![
        ("a".to_string(), Ok(job_of_file(&photo, None))),
        ("missing".to_string(), Err("The photo is no longer in the folder.".to_string())),
        ("b".to_string(), Ok(job_of_file(&photo, None))),
        ("c".to_string(), Ok(job_of_file(&photo, None))),
    ];
    let reported = export(jobs, small(Format::Jpeg, Conflict::Unique), &dir, Arc::default());
    let ids: Vec<&str> = reported.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["a", "missing", "b", "c"]);
    assert!(reported[1].1.is_err());
    let written: Vec<PathBuf> = reported.iter().filter_map(|(_, r)| r.as_ref().ok().cloned()).collect();
    assert_eq!(written, [dir.join("ricoh-gr3.jpg"), dir.join("ricoh-gr3 2.jpg"), dir.join("ricoh-gr3 3.jpg")]);
    assert_eq!(listing(&dir), ["ricoh-gr3 2.jpg", "ricoh-gr3 3.jpg", "ricoh-gr3.jpg"]);
    for path in &written {
        let (w, h) = decoded_size(path);
        assert_eq!(w.max(h), 480);
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn a_second_batch_overwrites_or_numbers_or_skips_as_chosen() {
    let dir = folder("conflict");
    let photo = fixture();
    let one = || vec![("a".to_string(), Ok(job_of_file(&photo, None)))];
    export(one(), small(Format::Png, Conflict::Unique), &dir, Arc::default());
    let first = std::fs::read(dir.join("ricoh-gr3.png")).expect("the first export");
    let overwritten = export(one(), Choices { bit_depth: 8, ..small(Format::Png, Conflict::Overwrite) }, &dir, Arc::default());
    assert_eq!(overwritten[0].1.as_deref().ok(), Some(dir.join("ricoh-gr3.png").as_path()));
    assert_ne!(std::fs::read(dir.join("ricoh-gr3.png")).expect("the overwrite"), first);
    let skipped = export(one(), small(Format::Png, Conflict::Skip), &dir, Arc::default());
    assert_eq!(skipped[0].1.as_deref().ok(), Some(dir.join("ricoh-gr3.png").as_path()));
    let numbered = export(one(), small(Format::Png, Conflict::Unique), &dir, Arc::default());
    assert_eq!(numbered[0].1.as_deref().ok(), Some(dir.join("ricoh-gr3 2.png").as_path()));
    assert_eq!(listing(&dir), ["ricoh-gr3 2.png", "ricoh-gr3.png"]);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn a_cancel_before_or_during_a_batch_stops_it_and_leaves_no_partial_files() {
    let dir = folder("cancel");
    let photo = fixture();
    let jobs: Vec<_> = (0..6).map(|n| (format!("p{n}"), Ok(job_of_file(&photo, None)))).collect();
    let before = export(jobs.clone(), small(Format::Jpeg, Conflict::Unique), &dir, Arc::new(AtomicBool::new(true)));
    assert!(before.is_empty());
    assert!(listing(&dir).is_empty());
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    let mut reported = Vec::new();
    run_batch(jobs, small(Format::Tiff, Conflict::Unique), Some(dir.clone()), None, cancel, |id, _name, result| {
        reported.push((id, result));
        stop.store(true, Ordering::Relaxed);
    });
    assert!((1..6).contains(&reported.len()), "{} of 6 reported after the cancel", reported.len());
    assert!(reported.iter().all(|(_, r)| r.is_ok()));
    let names = listing(&dir);
    assert!(names.iter().all(|n| n.ends_with(".tif") && !n.starts_with('.')), "{names:?}");
    assert!(names.len() >= reported.len());
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn a_film_batch_mixed_with_digital_exports_each_look() {
    if crate::stocks::lut_text(DEFAULT_NEGATIVE).is_err() {
        return;
    }
    let dir = folder("film");
    let photo = fixture();
    let film = FilmSettings { negative: Some(DEFAULT_NEGATIVE.into()), print: Some(DEFAULT_PRINT.into()), ..FilmSettings::default() };
    let jobs = vec![
        ("film".to_string(), Ok(job_of_file(&photo, Some(&film)))),
        ("digital".to_string(), Ok(job_of_file(&photo, None))),
    ];
    let reported = export(jobs, Choices { naming: Naming::Suffix, ..small(Format::Jpeg, Conflict::Unique) }, &dir, Arc::default());
    let written: Vec<PathBuf> = reported.iter().map(|(_, r)| r.clone().expect("each exports")).collect();
    assert_eq!(written, [dir.join("ricoh-gr3_export.jpg"), dir.join("ricoh-gr3_export 2.jpg")]);
    let pixels = |p: &Path| image::open(p).expect("decodes").to_rgb8().into_raw();
    assert_ne!(pixels(&written[0]), pixels(&written[1]));
    std::fs::remove_dir_all(dir).expect("cleanup");
}
