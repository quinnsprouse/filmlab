use std::path::PathBuf;

use serde_json::Value;

pub const RING_PHOTOS: usize = 3;
pub const RING_BYTES: usize = 384 << 20;
const DECODED_BYTES_PER_PIXEL: f64 = 16.0;

pub struct Neighbour {
    pub id: String,
    pub facts: String,
    pub path: PathBuf,
    pub bytes: usize,
}

pub fn prefetch_order(at: usize, len: usize, step: isize) -> Vec<usize> {
    [step, 2 * step, -step].into_iter().filter_map(|n| at.checked_add_signed(n)).filter(|i| *i < len).collect()
}

pub fn decoded_bytes(facts: &Value, max_edge: f64) -> usize {
    let (width, height) = (facts["width"].as_f64().unwrap_or(0.0), facts["height"].as_f64().unwrap_or(0.0));
    let scale = (max_edge / width.max(height).max(1.0)).min(1.0);
    let pixels = (width * scale).round() * (height * scale).round();
    (pixels * DECODED_BYTES_PER_PIXEL).max(0.0) as usize
}

pub fn ring(order: Vec<Neighbour>) -> Vec<Neighbour> {
    let mut held = 0usize;
    order
        .into_iter()
        .take(RING_PHOTOS)
        .take_while(|n| {
            held = held.saturating_add(n.bytes);
            held <= RING_BYTES
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn neighbour(id: &str, bytes: usize) -> Neighbour {
        Neighbour { id: id.into(), facts: String::new(), path: PathBuf::new(), bytes }
    }

    fn ids(kept: &[Neighbour]) -> Vec<&str> {
        kept.iter().map(|n| n.id.as_str()).collect()
    }

    #[test]
    fn prefetch_reaches_two_photos_along_the_step_and_one_back_within_the_folder() {
        assert_eq!(prefetch_order(5, 20, 1), vec![6, 7, 4]);
        assert_eq!(prefetch_order(5, 20, -1), vec![4, 3, 6]);
        assert_eq!(prefetch_order(18, 20, 1), vec![19, 17]);
        assert_eq!(prefetch_order(0, 20, -1), vec![1]);
        assert!(prefetch_order(0, 1, 1).is_empty());
    }

    #[test]
    fn the_ring_holds_three_preview_decodes_and_stops_at_its_budget() {
        let preview = decoded_bytes(&json!({"width": 3984, "height": 5977}), 2560.0);
        assert_eq!(preview, 1706 * 2560 * 16);
        let order = ["next", "after", "back", "far"].map(|id| neighbour(id, preview));
        assert_eq!(ids(&ring(order.into())), vec!["next", "after", "back"]);
        let huge = vec![neighbour("next", 200 << 20), neighbour("after", 200 << 20), neighbour("back", 10)];
        assert_eq!(ids(&ring(huge)), vec!["next"]);
    }
}
