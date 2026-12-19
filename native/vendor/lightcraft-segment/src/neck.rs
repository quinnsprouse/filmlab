//! The feature pyramid (`Sam3VisionNeck`): the backbone's 72 × 72 map at four scales
//! (288, 144, 72 and 36 per side), each projected to 256 channels.
//!
//! Modified work (Apache License 2.0, §4(b)): ported by the LightCraft contributors in 2026 from
//! the Python/PyTorch SAM 3 code of Hugging Face Transformers (`models/sam3/modeling_sam3.py`), Copyright The HuggingFace
//! Team and Meta Platforms, Inc.; translated to Rust on candle and restructured. See NOTICE.

use candle_core::{DType, Tensor};
use candle_nn::VarBuilder;

use crate::Result;
use crate::nn::{Conv3x3, PointwiseConv, Upsample2x2, settle};
use crate::vit::HIDDEN;

pub const FPN: usize = 256;

enum Scale {
    /// Two 2× transposed convolutions with GELU between (4×).
    Up4(Upsample2x2, Upsample2x2),
    Up2(Upsample2x2),
    Same,
    /// 2 × 2 max pooling (½×).
    Down2,
}

struct Level {
    scale: Scale,
    proj1: PointwiseConv,
    proj2: Conv3x3,
}

pub struct Neck {
    levels: Vec<Level>,
    dtype: DType,
}

impl Neck {
    /// `vb` at `…neck` (detector) or `tracker_neck`.
    pub fn new(vb: VarBuilder) -> Result<Self> {
        let mut levels = Vec::new();
        for (i, factor) in [4.0f32, 2.0, 1.0, 0.5].into_iter().enumerate() {
            let l = vb.pp(format!("fpn_layers.{i}"));
            let s = l.pp("scale_layers");
            let (scale, inter) = if factor == 4.0 {
                let a = Upsample2x2::new(HIDDEN, HIDDEN / 2, s.pp("0"))?;
                let b = Upsample2x2::new(HIDDEN / 2, HIDDEN / 4, s.pp("2"))?;
                (Scale::Up4(a, b), HIDDEN / 4)
            } else if factor == 2.0 {
                (Scale::Up2(Upsample2x2::new(HIDDEN, HIDDEN / 2, s.pp("0"))?), HIDDEN / 2)
            } else if factor == 1.0 {
                (Scale::Same, HIDDEN)
            } else {
                (Scale::Down2, HIDDEN)
            };
            levels.push(Level {
                scale,
                proj1: PointwiseConv::new(inter, FPN, l.pp("proj1"))?,
                proj2: Conv3x3::new(FPN, FPN, l.pp("proj2"))?,
            });
        }
        Ok(Self { levels, dtype: vb.dtype() })
    }

    /// `x`: the backbone's `[1, 1024, 72, 72]`; `n`: how many levels (from the finest) to compute.
    pub fn forward(&self, x: &Tensor, n: usize) -> Result<Vec<Tensor>> {
        let x = &x.to_dtype(self.dtype)?;
        let mut out = Vec::with_capacity(n);
        for l in self.levels.iter().take(n) {
            let y = match &l.scale {
                Scale::Up4(a, b) => b.forward(&a.forward(x)?.gelu_erf()?)?,
                Scale::Up2(a) => a.forward(x)?,
                Scale::Same => x.clone(),
                Scale::Down2 => x.max_pool2d(2)?,
            };
            let projected = l.proj1.forward(&y)?;
            settle(&projected)?;
            let level = l.proj2.forward(&projected)?;
            settle(&level)?;
            out.push(level);
        }
        Ok(out)
    }
}
