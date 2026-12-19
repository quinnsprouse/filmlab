use std::sync::{Arc, OnceLock};

use lightcraft_engine::pipeline::masks::{MatteKind, Mattes};
use lightcraft_raster::Image;
use rayon::prelude::*;

use crate::film::next_id;

pub const TIER_VISION: u8 = 1;
pub const TIER_SAM3: u8 = 2;
pub const TIER_EMBEDDED: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SemanticKind {
    Person = 0,
    Skin = 1,
    Subject = 2,
    Sky = 3,
    Foliage = 4,
    Water = 5,
    Snow = 6,
}

impl SemanticKind {
    pub fn from_u8(v: u8) -> Option<SemanticKind> {
        match v {
            0 => Some(SemanticKind::Person),
            1 => Some(SemanticKind::Skin),
            2 => Some(SemanticKind::Subject),
            3 => Some(SemanticKind::Sky),
            4 => Some(SemanticKind::Foliage),
            5 => Some(SemanticKind::Water),
            6 => Some(SemanticKind::Snow),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Face {
    pub box_norm: [f32; 4],
    pub hull: [[f32; 2]; 8],
    pub hull_len: u8,
    pub yaw: f32,
    pub quality: f32,
    pub reliability: f32,
}

impl Face {
    pub fn contains_core(&self, u: f32, v: f32) -> f32 {
        let [bx, by, bw, bh] = self.box_norm;
        if bw <= 1e-4 || bh <= 1e-4 {
            return 0.0;
        }
        if self.hull_len >= 3 {
            let n = (self.hull_len as usize).min(8);
            let mut cx = 0.0f32;
            let mut cy = 0.0f32;
            for p in &self.hull[..n] {
                cx += p[0];
                cy += p[1];
            }
            cx /= n as f32;
            cy /= n as f32;
            let su = cx + (u - cx) / 0.86;
            let sv = cy + (v - cy) / 0.86;
            if point_in_poly(su, sv, &self.hull[..n]) {
                return self.reliability.clamp(0.0, 1.0);
            }
            return 0.0;
        }
        let cx = bx + 0.5 * bw;
        let cy = by + 0.48 * bh;
        let rx = (0.34 * bw).max(1e-4);
        let ry = (0.38 * bh).max(1e-4);
        let dx = (u - cx) / rx;
        let dy = (v - cy) / ry;
        let d2 = dx * dx + dy * dy;
        if d2 >= 1.0 {
            0.0
        } else {
            let edge = ((1.0 - d2) / 0.35).clamp(0.0, 1.0);
            edge * self.reliability.clamp(0.0, 1.0)
        }
    }

    pub fn area(&self) -> f32 {
        (self.box_norm[2].max(0.0) * self.box_norm[3].max(0.0)).max(0.0)
    }
}

fn point_in_poly(x: f32, y: f32, poly: &[[f32; 2]]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = (poly[i][0], poly[i][1]);
        let (xj, yj) = (poly[j][0], poly[j][1]);
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / ((yj - yi) + 1e-12) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

#[derive(Clone, Debug, PartialEq)]
pub struct SemanticPlane {
    pub kind: SemanticKind,
    pub tier: u8,
    pub reliability: f32,
    pub alpha: Vec<u8>,
}

#[derive(Debug)]
pub struct SceneSemantics {
    pub id: u64,
    pub width: usize,
    pub height: usize,
    pub planes: Vec<SemanticPlane>,
    pub faces: Vec<Face>,
    pub classes: Vec<(String, f32)>,
    pub tiers: u8,
    mattes_cache: OnceLock<Option<Arc<Mattes>>>,
}

impl Clone for SceneSemantics {
    fn clone(&self) -> Self {
        let mattes_cache = OnceLock::new();
        if let Some(m) = self.mattes_cache.get() {
            let _ = mattes_cache.set(m.clone());
        }
        SceneSemantics {
            id: self.id,
            width: self.width,
            height: self.height,
            planes: self.planes.clone(),
            faces: self.faces.clone(),
            classes: self.classes.clone(),
            tiers: self.tiers,
            mattes_cache,
        }
    }
}

impl SceneSemantics {
    pub fn new(
        width: usize,
        height: usize,
        planes: Vec<SemanticPlane>,
        faces: Vec<Face>,
        classes: Vec<(String, f32)>,
        tiers: u8,
    ) -> SceneSemantics {
        let len = width.saturating_mul(height);
        let planes = planes
            .into_iter()
            .filter(|p| p.alpha.len() == len && len > 0)
            .collect();
        SceneSemantics { id: next_id(), width, height, planes, faces, classes, tiers, mattes_cache: OnceLock::new() }
    }

    pub fn mattes(&self) -> Option<Arc<Mattes>> {
        self.mattes_cache
            .get_or_init(|| {
                let mattes = self.to_mattes();
                (!mattes.is_empty()).then(|| Arc::new(mattes))
            })
            .clone()
    }

    pub fn synthetic(width: usize, height: usize) -> SceneSemantics {
        let mut person = vec![0u8; width * height];
        let mut skin = vec![0u8; width * height];
        let mut sky = vec![0u8; width * height];
        for j in 0..height {
            let v = j as f32 / height.saturating_sub(1).max(1) as f32;
            for i in 0..width {
                let u = i as f32 / width.saturating_sub(1).max(1) as f32;
                let idx = j * width + i;
                let bx = (u - 0.52) / 0.16;
                let by = (v - 0.64) / 0.28;
                let body = (1.0 - (bx * bx + by * by)).clamp(0.0, 1.0);
                let fx = (u - 0.52) / 0.07;
                let fy = (v - 0.44) / 0.09;
                let head = (1.0 - (fx * fx + fy * fy)).clamp(0.0, 1.0);
                let p = body.max(head);
                person[idx] = (p * 255.0).round() as u8;
                skin[idx] = (head * 255.0).round() as u8;
                if v < 0.32 && p < 0.1 {
                    let s = ((0.32 - v) / 0.08).clamp(0.0, 1.0);
                    sky[idx] = (s * 255.0).round() as u8;
                }
            }
        }
        let face = Face {
            box_norm: [0.45, 0.35, 0.14, 0.18],
            hull: [[0.0; 2]; 8],
            hull_len: 0,
            yaw: 0.0,
            quality: 0.9,
            reliability: 0.95,
        };
        SceneSemantics::new(
            width,
            height,
            vec![
                SemanticPlane { kind: SemanticKind::Person, tier: TIER_VISION, reliability: 0.92, alpha: person },
                SemanticPlane { kind: SemanticKind::Skin, tier: TIER_VISION, reliability: 0.90, alpha: skin },
                SemanticPlane { kind: SemanticKind::Sky, tier: TIER_SAM3, reliability: 0.90, alpha: sky },
            ],
            vec![face],
            vec![("portrait".into(), 0.9), ("sky".into(), 0.85)],
            TIER_VISION | TIER_SAM3,
        )
    }

    pub fn is_empty(&self) -> bool {
        self.planes.is_empty() && self.faces.is_empty()
    }

    pub fn plane(&self, kind: SemanticKind) -> Option<&SemanticPlane> {
        self.planes.iter().find(|p| p.kind == kind)
    }

    pub fn class_score(&self, name: &str) -> f32 {
        self.classes
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name) || k.to_ascii_lowercase().contains(&name.to_ascii_lowercase()))
            .map(|(_, s)| *s)
            .fold(0.0f32, f32::max)
    }

    pub fn sample_plane(plane: &SemanticPlane, w: usize, h: usize, u: f32, v: f32) -> f32 {
        if w < 2 || h < 2 || plane.alpha.len() != w * h {
            return 0.0;
        }
        let fx = (u * (w - 1) as f32).clamp(0.0, (w - 1) as f32);
        let fy = (v * (h - 1) as f32).clamp(0.0, (h - 1) as f32);
        let ix = (fx.floor() as usize).min(w - 2);
        let iy = (fy.floor() as usize).min(h - 2);
        let tx = fx - ix as f32;
        let ty = fy - iy as f32;
        let p00 = f32::from(plane.alpha[iy * w + ix]);
        let p10 = f32::from(plane.alpha[iy * w + ix + 1]);
        let p01 = f32::from(plane.alpha[(iy + 1) * w + ix]);
        let p11 = f32::from(plane.alpha[(iy + 1) * w + ix + 1]);
        let lo = p00 * (1.0 - tx) + p10 * tx;
        let hi = p01 * (1.0 - tx) + p11 * tx;
        ((lo * (1.0 - ty) + hi * ty) / 255.0) * plane.reliability.clamp(0.0, 1.0)
    }

    pub fn sample(&self, kind: SemanticKind, u: f32, v: f32) -> f32 {
        self.plane(kind).map_or(0.0, |p| Self::sample_plane(p, self.width, self.height, u, v))
    }

    pub fn sample_subject(&self, u: f32, v: f32) -> f32 {
        let p = self.sample(SemanticKind::Person, u, v);
        let s = self.sample(SemanticKind::Subject, u, v);
        p.max(s)
    }

    pub fn sample_face_core(&self, u: f32, v: f32) -> f32 {
        if self.faces.is_empty() {
            return 0.0;
        }
        let max_sqrt = self
            .faces
            .iter()
            .map(|f| f.area().sqrt())
            .fold(0.0f32, f32::max)
            .max(1e-4);
        let mut best = 0.0f32;
        for f in &self.faces {
            let c = f.contains_core(u, v);
            if c > 0.0 {
                let area_w = (f.area().sqrt() / max_sqrt).clamp(0.5, 1.0);
                best = best.max(c * area_w);
            }
        }
        best
    }

    pub fn resample_plane(&self, kind: SemanticKind, w: usize, h: usize, out_to_norm: [f64; 6]) -> Option<Vec<f32>> {
        let plane = self.plane(kind)?;
        if self.width < 2 || self.height < 2 || w == 0 || h == 0 {
            return None;
        }
        let [a, b, tx, c, d, ty] = out_to_norm;
        let mut out = vec![0.0f32; w * h];
        out.par_chunks_mut(w).enumerate().for_each(|(j, row)| {
            let py = j as f64 + 0.5;
            for (i, slot) in row.iter_mut().enumerate() {
                let px = i as f64 + 0.5;
                let nx = (a * px + b * py + tx).clamp(0.0, 1.0) as f32;
                let ny = (c * px + d * py + ty).clamp(0.0, 1.0) as f32;
                *slot = Self::sample_plane(plane, self.width, self.height, nx, ny);
            }
        });
        Some(out)
    }

    pub fn resample_subject(&self, w: usize, h: usize, out_to_norm: [f64; 6]) -> Option<Vec<f32>> {
        let person = self.resample_plane(SemanticKind::Person, w, h, out_to_norm);
        let subj = self.resample_plane(SemanticKind::Subject, w, h, out_to_norm);
        match (person, subj) {
            (Some(mut p), Some(s)) => {
                for (a, b) in p.iter_mut().zip(s) {
                    *a = a.max(b);
                }
                Some(p)
            }
            (Some(p), None) => Some(p),
            (None, Some(s)) => Some(s),
            (None, None) => None,
        }
    }

    pub fn to_mattes(&self) -> Mattes {
        let mut mattes = Mattes::default();
        if self.width == 0 || self.height == 0 {
            return mattes;
        }
        let push = |mattes: &mut Mattes, kind: MatteKind, plane: &SemanticPlane| {
            mattes.push(kind, Image { width: self.width, height: self.height, data: plane.alpha.clone() });
        };
        if let Some(p) = self.plane(SemanticKind::Sky) {
            push(&mut mattes, MatteKind::Sky, p);
        }
        if let Some(p) = self.plane(SemanticKind::Person) {
            push(&mut mattes, MatteKind::Person, p);
        } else if let Some(p) = self.plane(SemanticKind::Subject) {
            push(&mut mattes, MatteKind::Person, p);
        }
        if let Some(p) = self.plane(SemanticKind::Skin) {
            push(&mut mattes, MatteKind::Skin, p);
        }
        mattes
    }

    pub fn merged(&self, upgrade: &SceneSemantics) -> SceneSemantics {
        let (w, h) = (upgrade.width.max(self.width), upgrade.height.max(self.height));
        let mut planes = Vec::new();
        let rank = |tier: u8| match tier {
            t if (t & TIER_EMBEDDED) != 0 => 3u8,
            t if (t & TIER_SAM3) != 0 => 2u8,
            _ => 1u8,
        };
        let kinds = [
            SemanticKind::Person,
            SemanticKind::Skin,
            SemanticKind::Subject,
            SemanticKind::Sky,
            SemanticKind::Foliage,
            SemanticKind::Water,
            SemanticKind::Snow,
        ];
        for kind in kinds {
            let picked = match (self.plane(kind), upgrade.plane(kind)) {
                (Some(a), Some(b)) => {
                    if rank(b.tier) >= rank(a.tier) {
                        Some((b, upgrade.width, upgrade.height))
                    } else {
                        Some((a, self.width, self.height))
                    }
                }
                (Some(a), None) => Some((a, self.width, self.height)),
                (None, Some(b)) => Some((b, upgrade.width, upgrade.height)),
                (None, None) => None,
            };
            if let Some((p, pw, ph)) = picked {
                let alpha = if pw == w && ph == h {
                    p.alpha.clone()
                } else {
                    resize_u8(&p.alpha, pw, ph, w, h)
                };
                planes.push(SemanticPlane { kind, tier: p.tier, reliability: p.reliability, alpha });
            }
        }
        let faces = if !self.faces.is_empty() { self.faces.clone() } else { upgrade.faces.clone() };
        let classes = if !self.classes.is_empty() { self.classes.clone() } else { upgrade.classes.clone() };
        SceneSemantics::new(w, h, planes, faces, classes, self.tiers | upgrade.tiers)
    }
}

fn resize_u8(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if sw < 2 || sh < 2 || dw == 0 || dh == 0 || src.len() != sw * sh {
        return vec![0; dw * dh];
    }
    let mut out = vec![0u8; dw * dh];
    let sx_scale = (sw - 1) as f32 / dw.saturating_sub(1).max(1) as f32;
    let sy_scale = (sh - 1) as f32 / dh.saturating_sub(1).max(1) as f32;
    for j in 0..dh {
        let fy = j as f32 * sy_scale;
        let iy = (fy.floor() as usize).min(sh - 2);
        let ty = fy - iy as f32;
        for i in 0..dw {
            let fx = i as f32 * sx_scale;
            let ix = (fx.floor() as usize).min(sw - 2);
            let tx = fx - ix as f32;
            let p00 = f32::from(src[iy * sw + ix]);
            let p10 = f32::from(src[iy * sw + ix + 1]);
            let p01 = f32::from(src[(iy + 1) * sw + ix]);
            let p11 = f32::from(src[(iy + 1) * sw + ix + 1]);
            let lo = p00 * (1.0 - tx) + p10 * tx;
            let hi = p01 * (1.0 - tx) + p11 * tx;
            out[j * dw + i] = (lo * (1.0 - ty) + hi * ty).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}
