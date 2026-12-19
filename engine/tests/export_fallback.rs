use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use filmlab_engine::core::{CapturedExport, Engine, PhotoState, encode_export, finish_export_while, probe};
use filmlab_engine::gpu::{self, Block, Program, Runner};
use serde_json::{Value, json};

struct UnavailableGpu(Arc<AtomicUsize>);

impl Runner for UnavailableGpu {
    fn upload(&self, _: Block<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn run(&self, _: Program<'_>) -> bool {
        self.0.fetch_add(1, Ordering::Relaxed);
        false
    }
}

#[test]
fn a_failed_gpu_export_matches_cpu_and_obeys_cancellation() {
    let calls = Arc::new(AtomicUsize::new(0));
    assert!(gpu::install(Box::new(UnavailableGpu(calls.clone()))));
    let bytes = include_bytes!("fixtures/lightcraft-golden.png");
    let probed: Value = serde_json::from_str(&probe("print.png", bytes).unwrap()).unwrap();
    let facts = probed["facts"].to_string();
    let state = serde_json::to_string(&PhotoState::default()).unwrap();
    let film = json!({"physical": {"stock": "portra400", "enlargerCmy": [20, 0, -20]}}).to_string();
    let mut engine = Engine::new();
    engine.load("print", &facts, bytes, 0).unwrap();

    for space in ["srgb", "displayP3"] {
        let options = json!({"format": "png", "colorSpace": space, "metadata": "none", "resize": {"mode":"longEdge", "value": 321}}).to_string();
        let mut capture = || engine.capture_export_while("print", &facts, &state, &options, &film, None).unwrap().unwrap();
        let finish = |stage| encode_export(finish_export_while(stage, None).unwrap().unwrap()).unwrap();
        gpu::set_enabled(false);
        let before = calls.load(Ordering::Relaxed);
        let cpu = capture();
        assert!(matches!(cpu, CapturedExport::Ready(_)));
        let reference = finish(cpu);
        assert_eq!(calls.load(Ordering::Relaxed), before, "CPU rendering still used the GPU");

        gpu::set_enabled(true);
        let cancelled = capture();
        assert!(matches!(cancelled, CapturedExport::Physical(_)));
        assert!(finish_export_while(cancelled, Some(Arc::new(|| false))).unwrap().is_none());
        assert_eq!(calls.load(Ordering::Relaxed), before, "a cancelled export submitted GPU work");
        let fallback = finish(capture());
        assert!(calls.load(Ordering::Relaxed) > before);
        assert!(reference == fallback, "{space} changed when GPU rendering failed");
    }
}
