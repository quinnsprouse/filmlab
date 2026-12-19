use std::path::Path;

use filmlab_engine::core::{Engine, probe, read_sidecar};
use serde_json::{Value, json};

const IDENTITY_CUBE: &str = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
const WARM_CUBE: &str = "LUT_3D_SIZE 2\n0.02 0 0\n1 0 0\n0.02 0.95 0\n1 0.95 0\n0.02 0 0.9\n1 0 0.9\n0.02 0.95 0.9\n1 0.95 0.9\n";

struct Photo {
    raw: Vec<u8>,
    facts: String,
    settings: Value,
}

fn photo() -> Photo {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let raw = std::fs::read(dir.join(".cache/ricoh-gr3.dng")).expect("the fixture raw (run scripts/fixtures.sh)");
    let xmp = std::fs::read_to_string(dir.join("ricoh-gr3.xmp")).expect("the fixture sidecar");
    let probed: Value = serde_json::from_str(&probe("R0000001.DNG", &raw).unwrap()).unwrap();
    let facts = probed["facts"].to_string();
    let state: Value = serde_json::from_str(&read_sidecar(&facts, &xmp).unwrap()).unwrap();
    Photo { raw, facts, settings: state["settings"].clone() }
}

fn engine_with(p: &Photo) -> Engine {
    let mut engine = Engine::new();
    engine.load("photo", &p.facts, &p.raw, 768).unwrap();
    engine.load_lut("identity", IDENTITY_CUBE).unwrap();
    engine.load_lut("warm", WARM_CUBE).unwrap();
    engine
}

fn physical_looks() -> Vec<Value> {
    [
        json!({"stock": "portra400", "outputMode": "ra4"}),
        json!({"stock": "portra400", "outputMode": "ra4", "filmEv": 0.00004}),
        json!({"stock": "gold200", "outputMode": "frontier"}),
        json!({"stock": "fuji400h", "outputMode": "noritsu"}),
        json!({"stock": "ektachrome100", "outputMode": "ra4"}),
        json!({"stock": "trix400", "outputMode": "ra4"}),
        json!({"stock": "portra400", "outputMode": "ra4", "paperGrade": 1.6}),
        json!({"stock": "portra400", "outputMode": "ra4", "pushStops": 1.0, "halation": 0.4}),
        json!({"stock": "gold200", "outputMode": "ra4", "grain": 0.5, "enlargerCmy": [0.05, 0.0, -0.05]}),
    ]
    .into_iter()
    .map(|physical| json!({"physical": physical}))
    .collect()
}

fn lut_looks() -> Vec<Value> {
    vec![json!({"negative": "identity", "print": "identity"}), json!({"negative": "warm", "print": "identity"}), json!({"negative": "identity", "print": "warm"})]
}

fn view(stages: &str, film: &Value) -> String {
    let draft = stages.starts_with("draft");
    json!({"maxW": 480, "maxH": 480, "stages": stages, "applyCrop": true, "draft": draft, "film": film}).to_string()
}

#[test]
fn cached_depth_depends_on_mask_confidence_and_source() {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use filmlab_engine::core::{FieldStore, install_field_store};
    use filmlab_engine::darkroom::{DepthMap, SceneSemantics, SemanticKind, SemanticPlane, TIER_SAM3, TIER_VISION};

    #[derive(Default)]
    struct Fields(Arc<Mutex<HashMap<u64, Vec<u8>>>>);

    impl FieldStore for Fields {
        fn load(&self, key: u64) -> Option<Vec<u8>> {
            self.0.lock().unwrap().get(&key).cloned()
        }

        fn store(&self, key: u64, data: &[u8]) {
            self.0.lock().unwrap().insert(key, data.to_vec());
        }
    }

    let fields = Fields::default();
    let entries = fields.0.clone();
    assert!(install_field_store(Box::new(fields)));
    let photo = photo();
    let mut engine = engine_with(&photo);
    engine.set_depth("photo", Some(DepthMap::synthetic(192, 128).into()));
    let view = json!({"maxW": 192, "maxH": 128, "film": {"physical": {"stock": "portra400"}}}).to_string();
    let mut render = |tier, reliability| {
        let mut sky = SemanticPlane { kind: SemanticKind::Sky, tier, reliability, alpha: vec![0; 48 * 32] };
        sky.alpha[..48 * 12].fill(255);
        let sem = SceneSemantics::new(48, 32, vec![sky], vec![], vec![], TIER_SAM3 | TIER_VISION);
        engine.set_semantics("photo", Some(sem.into()));
        engine.render("photo", &photo.settings.to_string(), &view).unwrap().rgba
    };
    let first = render(TIER_SAM3, 0.9);
    render(TIER_VISION, 0.9);
    render(TIER_SAM3, 0.3);
    assert!(render(TIER_SAM3, 0.9) == first);
    assert_eq!(entries.lock().unwrap().len(), 3);
}

#[test]
fn cycling_film_looks_develops_the_scene_once_per_view() {
    let p = photo();
    let settings = p.settings.to_string();
    for looks in [physical_looks(), lut_looks()] {
        for stages in ["mcp", "loupe", "draft", "prefetch"] {
            let mut engine = engine_with(&p);
            for film in &looks {
                engine.render("photo", &settings, &view(stages, film)).unwrap();
            }
            for film in looks.iter().rev() {
                engine.render("photo", &settings, &view(stages, film)).unwrap();
            }
            assert_eq!(engine.scene_captures(), 1, "{stages}: {} looks developed the scene more than once", looks.len());
        }
    }
}

#[test]
fn a_reused_scene_renders_each_look_as_a_fresh_engine_does() {
    let p = photo();
    let settings = p.settings.to_string();
    let looks: Vec<Value> = physical_looks().into_iter().chain(lut_looks()).collect();
    let mut cycling = engine_with(&p);
    for film in &looks {
        let reused = cycling.render("photo", &settings, &view("mcp", film)).unwrap();
        let fresh = engine_with(&p).render("photo", &settings, &view("mcp", film)).unwrap();
        assert_eq!((reused.width, reused.height), (fresh.width, fresh.height));
        assert!(reused.rgba == fresh.rgba, "{film}: the reused scene rendered different pixels");
    }
}

#[test]
fn a_develop_change_develops_the_scene_again() {
    let p = photo();
    let film = &physical_looks()[0];
    let mut engine = engine_with(&p);
    let mut settings = p.settings.clone();
    engine.render("photo", &settings.to_string(), &view("loupe", film)).unwrap();
    settings["light"]["exposure"] = json!(0.5);
    engine.render("photo", &settings.to_string(), &view("loupe", film)).unwrap();
    assert_eq!(engine.scene_captures(), 1, "the physical scene leaves exposure to the film's own exposure");
    settings["detail"]["nr_luminance"] = json!(40.0);
    engine.render("photo", &settings.to_string(), &view("loupe", film)).unwrap();
    assert_eq!(engine.scene_captures(), 2);
    engine.render("photo", &settings.to_string(), &view("loupe", &lut_looks()[0])).unwrap();
    assert_eq!(engine.scene_captures(), 3, "the LUT path develops with the tone settings a physical scene leaves out");
}
