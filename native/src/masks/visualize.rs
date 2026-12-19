use serde_json::{Value, json};

pub const DEFAULT_OVERLAY_COLOR: [u8; 3] = [255, 48, 48];
pub const DEFAULT_OVERLAY_OPACITY: u8 = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MaskInspectView {
    Rubylith,
    RubylithBw,
    OnBlack,
    OnWhite,
    Matte,
    Contour,
}

impl MaskInspectView {
    pub const ALL: [Self; 6] = [
        Self::Rubylith,
        Self::RubylithBw,
        Self::OnBlack,
        Self::OnWhite,
        Self::Matte,
        Self::Contour,
    ];

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "rubylith" | "color" | "fill" => Some(Self::Rubylith),
            "rubylith_bw" | "color_on_bw" | "coloronbw" => Some(Self::RubylithBw),
            "on_black" | "image_on_black" | "imageonblack" => Some(Self::OnBlack),
            "on_white" | "image_on_white" | "imageonwhite" => Some(Self::OnWhite),
            "matte" | "white_on_black" | "whiteonblack" => Some(Self::Matte),
            "contour" => Some(Self::Contour),
            _ => None,
        }
    }

    pub fn as_name(self) -> &'static str {
        match self {
            Self::Rubylith => "rubylith",
            Self::RubylithBw => "rubylith_bw",
            Self::OnBlack => "on_black",
            Self::OnWhite => "on_white",
            Self::Matte => "matte",
            Self::Contour => "contour",
        }
    }

    pub fn engine_view(self) -> &'static str {
        match self {
            Self::Rubylith => "color",
            Self::RubylithBw => "colorOnBw",
            Self::OnBlack => "imageOnBlack",
            Self::OnWhite => "imageOnWhite",
            Self::Matte => "whiteOnBlack",
            Self::Contour => "contour",
        }
    }

    pub fn to_engine_overlay(self, id: Option<u32>, color: [u8; 3], opacity: u8) -> Value {
        match id {
            Some(id) => json!({
                "kind": "mask",
                "id": id,
                "view": self.engine_view(),
                "color": color,
                "opacity": opacity,
            }),
            None => json!({
                "kind": "allMasks",
                "view": self.engine_view(),
                "color": color,
                "opacity": opacity,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MatteStats {
    pub coverage_pct: f64,
    pub core_pct: f64,
    pub soft_edge_pct: f64,
    pub bbox: Option<[f64; 4]>,
}

pub fn matte_stats_from_rgba(rgba: &[u8], w: u32, h: u32) -> MatteStats {
    let total = (w as usize) * (h as usize);
    if total == 0 || rgba.len() < total * 4 {
        return MatteStats { coverage_pct: 0.0, core_pct: 0.0, soft_edge_pct: 0.0, bbox: None };
    }
    let mut sum = 0.0_f64;
    let mut core = 0usize;
    let mut support = 0usize;
    let mut soft = 0usize;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (w as usize, h as usize, 0usize, 0usize);
    for y in 0..h as usize {
        let row = y * w as usize;
        for x in 0..w as usize {
            let a = f64::from(rgba[(row + x) * 4]) / 255.0;
            sum += a;
            if a >= 0.95 {
                core += 1;
            }
            if a >= 0.05 {
                support += 1;
                if a < 0.95 {
                    soft += 1;
                }
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    let wf = w as f64;
    let hf = h as f64;
    let bbox = (support > 0).then(|| {
        [
            min_x as f64 / wf,
            min_y as f64 / hf,
            (max_x + 1) as f64 / wf,
            (max_y + 1) as f64 / hf,
        ]
    });
    MatteStats {
        coverage_pct: (sum / total as f64) * 100.0,
        core_pct: (core as f64 / total as f64) * 100.0,
        soft_edge_pct: if support > 0 { (soft as f64 / support as f64) * 100.0 } else { 0.0 },
        bbox,
    }
}

pub fn auto_crop_region(bbox: [f64; 4], src_w: u32, src_h: u32) -> [f64; 4] {
    let [x0, y0, x1, y1] = bbox;
    let bw = (x1 - x0).max(1e-4);
    let bh = (y1 - y0).max(1e-4);
    let min_x = 24.0 / src_w.max(1) as f64;
    let min_y = 24.0 / src_h.max(1) as f64;
    let pad_x = (bw * 0.10).max(min_x);
    let pad_y = (bh * 0.10).max(min_y);
    [
        (x0 - pad_x).clamp(0.0, 1.0),
        (y0 - pad_y).clamp(0.0, 1.0),
        (x1 + pad_x).clamp(0.0, 1.0),
        (y1 + pad_y).clamp(0.0, 1.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_json_matches_engine_names() {
        let v = MaskInspectView::OnBlack.to_engine_overlay(Some(7), DEFAULT_OVERLAY_COLOR, DEFAULT_OVERLAY_OPACITY);
        assert_eq!(v["kind"], "mask");
        assert_eq!(v["id"], 7);
        assert_eq!(v["view"], "imageOnBlack");
        let w = MaskInspectView::OnWhite.to_engine_overlay(None, DEFAULT_OVERLAY_COLOR, 60);
        assert_eq!(w["kind"], "allMasks");
        assert_eq!(w["view"], "imageOnWhite");
    }

    #[test]
    fn matte_stats_measure_coverage_soft_edge_and_bbox() {
        let mut rgba = vec![0u8; 10 * 10 * 4];
        for y in 2..6 {
            for x in 3..7 {
                let v = if x == 3 { 128 } else { 255 };
                let o = (y * 10 + x) * 4;
                rgba[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let s = matte_stats_from_rgba(&rgba, 10, 10);
        assert_eq!(s.bbox, Some([0.3, 0.2, 0.7, 0.6]));
        assert!((s.core_pct - 12.0).abs() < 1e-6);
        assert!((s.soft_edge_pct - 25.0).abs() < 1e-6);
        assert!(s.coverage_pct > 13.5 && s.coverage_pct < 14.5);
    }

    #[test]
    fn auto_crop_pads_with_minimum_source_margin() {
        let r = auto_crop_region([0.4, 0.4, 0.5, 0.5], 1000, 1000);
        assert!((r[0] - 0.376).abs() < 1e-6);
        assert!((r[2] - 0.524).abs() < 1e-6);
    }
}
