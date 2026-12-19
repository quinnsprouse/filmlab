//! The SAM 3 vision backbone: a 32-layer ViT (Perception Encoder) with 2-D axial rotary
//! position encoding, windowed attention (24 × 24) in most layers and global attention in four.
//!
//! Modified work (Apache License 2.0, §4(b)): ported by the LightCraft contributors in 2026 from
//! the Python/PyTorch SAM 3 code of Hugging Face Transformers (`models/sam3/modeling_sam3.py`), Copyright The HuggingFace
//! Team and Meta Platforms, Inc.; translated to Rust on candle and restructured. See NOTICE.

use std::sync::atomic::{AtomicBool, Ordering};

use candle_core::{DType, Device, Module, Tensor};
use candle_nn::{Conv2d, Conv2dConfig, LayerNorm, VarBuilder};

use crate::fused::{self, Epilogue, HeadLayout, Rope};
use crate::nn::{ln, settle};
use crate::{Error, Result};

pub const IMAGE: usize = 1008;
pub const PATCH: usize = 14;
/// Patches per side (72).
pub const GRID: usize = IMAGE / PATCH;
pub const HIDDEN: usize = 1024;
const HEADS: usize = 16;
const HEAD_DIM: usize = HIDDEN / HEADS;
const LAYERS: usize = 32;
const MLP: usize = 4736;
const WINDOW: usize = 24;
const GLOBAL: [usize; 4] = [7, 15, 23, 31];
const PRETRAIN_GRID: usize = 336 / PATCH;
const EPS: f64 = 1e-6;
const LAYERS_PER_SETTLE: usize = 4;

/// Cosine and sine tables `[N, head_dim]` for a `side × side` grid whose coordinates are scaled
/// by `scale` (`Sam3ViTRotaryEmbedding`: x frequencies then y, each duplicated pairwise).
fn rope_tables(side: usize, scale: f64, device: &Device) -> Result<(Tensor, Tensor)> {
    let spatial = HEAD_DIM / 2;
    let inv: Vec<f64> = (0..spatial).step_by(2).map(|i| 1.0 / 10000f64.powf(i as f64 / spatial as f64)).collect();
    let n = side * side;
    let (mut cos, mut sin) = (Vec::with_capacity(n * HEAD_DIM), Vec::with_capacity(n * HEAD_DIM));
    for r in 0..side {
        for c in 0..side {
            let (x, y) = (c as f64 * scale, r as f64 * scale);
            for pos in [x, y] {
                for f in &inv {
                    let a = (pos * f) as f32 as f64;
                    let (s, co) = (a.sin() as f32, a.cos() as f32);
                    cos.extend([co, co]);
                    sin.extend([s, s]);
                }
            }
        }
    }
    Ok((Tensor::from_vec(cos, (n, HEAD_DIM), device)?, Tensor::from_vec(sin, (n, HEAD_DIM), device)?))
}

struct Projection {
    weight: Tensor,
    bias: Tensor,
}

impl Projection {
    fn load(input: usize, output: usize, vb: VarBuilder) -> Result<Self> {
        Ok(Self { weight: vb.get((output, input), "weight")?, bias: vb.get(output, "bias")? })
    }

    fn packed(input: usize, output: usize, vb: VarBuilder) -> Result<Self> {
        let device = vb.device().clone();
        let host = vb.set_device(Device::Cpu);
        let [q, k, v] = ["q_proj", "k_proj", "v_proj"].map(|name| Self::load(input, output, host.pp(name)));
        let (q, k, v) = (q?, k?, v?);
        let weight = Tensor::cat(&[&q.weight, &k.weight, &v.weight], 0)?.to_device(&device)?;
        let bias = Tensor::cat(&[&q.bias, &k.bias, &v.bias], 0)?.to_device(&device)?;
        Ok(Self { weight, bias })
    }

    fn forward(&self, x: &Tensor, epilogue: Epilogue) -> Result<Tensor> {
        fused::linear(x, &self.weight, &self.bias, epilogue)
    }
}

struct Layer {
    ln1: LayerNorm,
    qkv: Projection,
    o: Projection,
    ln2: LayerNorm,
    fc1: Projection,
    fc2: Projection,
    heads: HeadLayout,
}

impl Layer {
    fn forward(&self, x: &Tensor, rope: &Rope) -> Result<Tensor> {
        let qkv = self.qkv.forward(&self.ln1.forward(x)?, Epilogue::Bias)?;
        let attended = fused::windowed_attention(&qkv, rope, self.heads, (HEAD_DIM as f64).powf(-0.5))?;
        let x = self.o.forward(&attended, Epilogue::Residual(x))?;
        let h = self.fc1.forward(&self.ln2.forward(&x)?, Epilogue::Gelu)?;
        self.fc2.forward(&h, Epilogue::Residual(&x))
    }
}

fn rope(side: usize, scale: f64, dtype: DType, device: &Device) -> Result<Rope> {
    let (cos, sin) = rope_tables(side, scale, device)?;
    Rope::new(cos.to_dtype(dtype)?, sin.to_dtype(dtype)?)
}

pub struct Vit {
    patch: Conv2d,
    pos: Tensor,
    ln_pre: LayerNorm,
    layers: Vec<Layer>,
    rope_window: Rope,
    rope_global: Rope,
}

impl Vit {
    /// `vb` at `detector_model.vision_encoder.backbone`.
    pub fn new(vb: VarBuilder) -> Result<Self> {
        let device = vb.device().clone();
        let cfg = Conv2dConfig { stride: PATCH, ..Default::default() };
        let patch = candle_nn::conv2d_no_bias(3, HIDDEN, PATCH, cfg, vb.pp("embeddings.patch_embeddings.projection"))?;
        let pos = vb.get((1, PRETRAIN_GRID * PRETRAIN_GRID, HIDDEN), "embeddings.position_embeddings")?;
        // tile (not interpolate) the 24 × 24 pretraining table over the 72 × 72 grid
        let reps = GRID.div_ceil(PRETRAIN_GRID);
        let pos = pos
            .reshape((1, PRETRAIN_GRID, PRETRAIN_GRID, HIDDEN))?
            .repeat((1, reps, reps, 1))?
            .narrow(1, 0, GRID)?
            .narrow(2, 0, GRID)?
            .reshape((1, GRID * GRID, HIDDEN))?;
        let mut layers = Vec::with_capacity(LAYERS);
        for i in 0..LAYERS {
            let l = vb.pp(format!("layers.{i}"));
            let window = if GLOBAL.contains(&i) { GRID } else { WINDOW };
            layers.push(Layer {
                ln1: ln(HIDDEN, EPS, l.pp("layer_norm1"))?,
                qkv: Projection::packed(HIDDEN, HIDDEN, l.pp("attention"))?,
                o: Projection::load(HIDDEN, HIDDEN, l.pp("attention.o_proj"))?,
                ln2: ln(HIDDEN, EPS, l.pp("layer_norm2"))?,
                fc1: Projection::load(HIDDEN, MLP, l.pp("mlp.fc1"))?,
                fc2: Projection::load(MLP, HIDDEN, l.pp("mlp.fc2"))?,
                heads: HeadLayout { side: GRID, window, heads: HEADS, head_dim: HEAD_DIM },
            });
        }
        Ok(Self {
            patch,
            pos,
            ln_pre: ln(HIDDEN, EPS, vb.pp("layer_norm"))?,
            layers,
            rope_window: rope(WINDOW, 1.0, vb.dtype(), &device)?,
            rope_global: rope(GRID, WINDOW as f64 / GRID as f64, vb.dtype(), &device)?,
        })
    }

    pub fn dtype(&self) -> candle_core::DType {
        self.pos.dtype()
    }

    /// `pixels`: `[1, 3, 1008, 1008]` normalized to −1..1. Returns `[1, 1024, 72, 72]`.
    pub fn forward(&self, pixels: &Tensor) -> Result<Tensor> {
        self.forward_cancellable(pixels, &AtomicBool::new(false))
    }

    pub fn forward_cancellable(&self, pixels: &Tensor, cancel: &AtomicBool) -> Result<Tensor> {
        let images = (0..pixels.dim(0)?).map(|i| self.forward_image(&pixels.narrow(0, i, 1)?, cancel)).collect::<Result<Vec<_>>>()?;
        Ok(Tensor::cat(&images, 0)?)
    }

    fn forward_image(&self, pixels: &Tensor, cancel: &AtomicBool) -> Result<Tensor> {
        let x = self.patch.forward(pixels)?; // [1, C, 72, 72]
        let x = x.flatten_from(2)?.transpose(1, 2)?.broadcast_add(&self.pos)?;
        let mut x = self.ln_pre.forward(&x)?;
        for (index, l) in self.layers.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let rope = if l.heads.window == WINDOW { &self.rope_window } else { &self.rope_global };
            x = l.forward(&x, rope)?;
            if (index + 1).is_multiple_of(LAYERS_PER_SETTLE) {
                settle(&x)?;
            }
        }
        Ok(x.transpose(1, 2)?.reshape((1, HIDDEN, GRID, GRID))?.contiguous()?)
    }
}
