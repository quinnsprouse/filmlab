pub mod header;
pub mod sam3;
pub mod vision;

use std::path::Path;

use filmlab_engine::core::{self, Decoded, DevelopSettings};
use filmlab_engine::darkroom::{SceneSemantics, TIER_VISION};

use crate::cache;

const VISION_SIDE: usize = 1024;

pub trait SemanticProvider: Send + Sync {
    fn tier(&self) -> u8;
    fn available(&self) -> bool;
    fn analyse(&self, rgba: &[u8], w: usize, h: usize) -> Result<SceneSemantics, String>;
}

struct SyntheticSemanticProvider;

impl SemanticProvider for SyntheticSemanticProvider {
    fn tier(&self) -> u8 {
        TIER_VISION
    }

    fn available(&self) -> bool {
        true
    }

    fn analyse(&self, _rgba: &[u8], w: usize, h: usize) -> Result<SceneSemantics, String> {
        Ok(SceneSemantics::synthetic(w, h))
    }
}

fn synthetic() -> bool {
    std::env::var("FILMLAB_SEMANTICS").is_ok_and(|v| v == "synthetic")
}

pub fn provider() -> Box<dyn SemanticProvider> {
    if synthetic() { Box::new(SyntheticSemanticProvider) } else { Box::new(vision::AppleVisionProvider) }
}

pub fn release_models() {
    if crate::model_queue::keep_models_warm() {
        return;
    }
    sam3::shutdown_worker_soon();
    crate::ml::forget_cached_frames();
}

pub fn release_all_models() {
    sam3::shutdown_worker();
    crate::depth::shutdown_worker();
    crate::ml::unload_all();
}

pub fn available() -> bool {
    provider().available()
}

fn embedded_semantics_beside(path: &Path) -> Result<Option<SceneSemantics>, String> {
    match header::embedded_masks(path) {
        header::EmbeddedMasks::Absent => Ok(None),
        header::EmbeddedMasks::Present | header::EmbeddedMasks::Unknown => core::embedded_semantics_of_file(path).map_err(|e| e.to_string()),
    }
}

pub fn estimate_for_file(path: &Path, facts: &str, defaults: &DevelopSettings, decoded: Option<Decoded>) -> Result<SceneSemantics, String> {
    estimate_for_file_cancellable(path, facts, defaults, decoded, None)
}

pub fn estimate_for_file_cancellable(
    path: &Path,
    facts: &str,
    defaults: &DevelopSettings,
    decoded: Option<Decoded>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<SceneSemantics, String> {
    let _zone = crate::profile::zone!("semantics estimate");
    let stopped = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed));
    if stopped() {
        return Err("semantics estimation cancelled".into());
    }
    let key = cache::key(path);
    if let Some(cached) = key.as_ref().and_then(cache::semantics) {
        return Ok(cached);
    }
    let prov = provider();
    if !prov.available() {
        return Err("semantic provider is unavailable".into());
    }
    let embedded = embedded_semantics_beside(path)?;
    if stopped() {
        return Err("semantics estimation cancelled".into());
    }
    let frame = crate::perf::background(|| crate::ml::frame::frame(path, facts, defaults, decoded))?;
    if stopped() {
        return Err("semantics estimation cancelled".into());
    }
    let (rgba, w, h) = frame.rgba_within(VISION_SIDE);
    let vis = if synthetic() {
        prov.analyse(&rgba, w, h)?
    } else {
        let (semantics, people) = vision::AppleVisionProvider.analyse_with_instances(&rgba, w, h)?;
        vision::remember_instances(path, people);
        semantics
    };
    let out = match embedded {
        Some(emb) => vis.merged(&emb),
        None => vis,
    };
    if !synthetic()
        && let Some(k) = &key
    {
        cache::store_semantics(k, &out);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Summary {
        width: usize,
        height: usize,
        planes: Vec<(String, Vec<u8>)>,
    }

    fn summary(semantics: Option<&SceneSemantics>) -> Option<Summary> {
        semantics.map(|s| Summary {
            width: s.width,
            height: s.height,
            planes: s.planes.iter().map(|p| (format!("{:?}", p.kind), p.alpha.clone())).collect(),
        })
    }

    #[test]
    fn embedded_semantics_read_sparsely_match_a_whole_file_read() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let folders = [root.join("engine/tests/fixtures/.cache"), root.join(".scratch/mcp-photos")];
        let photos: Vec<_> = folders
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dng")))
            .collect();
        assert!(!photos.is_empty(), "run scripts/fixtures.sh");
        for photo in photos {
            let whole = core::embedded_semantics(&std::fs::read(&photo).expect("read photo"));
            let sparse = embedded_semantics_beside(&photo).expect("sparse read");
            assert_eq!(summary(sparse.as_ref()), summary(whole.as_ref()), "{}", photo.display());
        }
    }
}
