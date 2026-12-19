//! Shared building blocks: attention, MLPs, layer norms, sine position encodings.
//!
//! Modified work (Apache License 2.0, §4(b)): ported by the LightCraft contributors in 2026 from
//! the Python/PyTorch SAM 3 code of Hugging Face Transformers (`models/sam3/modeling_sam3.py`, `models/sam3_tracker`), Copyright The HuggingFace
//! Team and Meta Platforms, Inc.; translated to Rust on candle and restructured. See NOTICE.

use candle_core::{D, DType, Device, Module, Tensor};
use candle_nn::{LayerNorm, VarBuilder};

use crate::fused::{self, Epilogue};
use crate::Result;

/// `nn.LayerNorm(d)` (PyTorch's default eps).
pub const TORCH_LN_EPS: f64 = 1e-5;

pub fn ln(d: usize, eps: f64, vb: VarBuilder) -> Result<LayerNorm> {
    Ok(candle_nn::layer_norm(d, eps, vb)?)
}

pub fn linear(i: usize, o: usize, vb: VarBuilder) -> Result<Linear> {
    Ok(Linear { weight: vb.get((o, i), "weight")?, bias: vb.get(o, "bias")? })
}

pub struct Linear {
    weight: Tensor,
    bias: Tensor,
}

impl Linear {
    pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
        fused::linear(x, &self.weight, &self.bias, Epilogue::Bias)
    }

    pub fn forward_relu(&self, x: &Tensor) -> Result<Tensor> {
        fused::linear(x, &self.weight, &self.bias, Epilogue::Relu)
    }

    pub fn forward_gelu(&self, x: &Tensor) -> Result<Tensor> {
        fused::linear(x, &self.weight, &self.bias, Epilogue::Gelu)
    }
}

/// Largest attention-score block computed at once (elements): the 5184-token global layers
/// would otherwise need ~1.7 GB for all 16 heads.
const SCORE_BLOCK: usize = 64 << 20;

/// Head sizes candle's fused Metal attention kernel is built for.
const FUSED_HEAD_DIMS: [usize; 7] = [32, 64, 72, 80, 96, 128, 256];

/// why: candle 0.9.2 sends 8 or fewer queries to `call_sdpa_vector`, whose grid covers only
/// batch × heads, so it computes the first query row and leaves the rest unwritten.
const VECTOR_KERNEL_QUERIES: usize = 8;

/// Whether candle's fused Metal kernel computes this attention without materializing scores.
fn fused(q: &Tensor, k: &Tensor, v: &Tensor, bias: Option<&Tensor>) -> Result<bool> {
    let (_, _, lq, d) = q.dims4()?;
    Ok(bias.is_none()
        && q.device().is_metal()
        && lq > VECTOR_KERNEL_QUERIES
        && FUSED_HEAD_DIMS.contains(&d)
        && k.dim(3)? == d
        && v.dim(3)? == d
        && q.dtype() == k.dtype()
        && q.dtype() == v.dtype())
}

/// Scaled dot-product attention on `[B, H, L, d]` tensors, with an optional additive bias
/// broadcastable to `[B, H, Lq, Lk]`. Unbiased attention on Metal runs fused; otherwise heads are
/// processed in groups to bound memory.
pub fn sdpa(q: &Tensor, k: &Tensor, v: &Tensor, bias: Option<&Tensor>, scale: f64) -> Result<Tensor> {
    if fused(q, k, v, bias)? {
        return Ok(candle_nn::ops::sdpa(&at_buffer_start(q)?, &at_buffer_start(k)?, &at_buffer_start(v)?, None, false, scale as f32, 1.0)?);
    }
    blocked_sdpa(q, k, v, bias, scale)
}

/// why: candle 0.9.2's fused attention binds each input's start offset (in elements) as a Metal
/// byte offset, so a view that does not start its buffer reads the wrong memory.
fn at_buffer_start(t: &Tensor) -> Result<Tensor> {
    if t.is_contiguous() && t.layout().start_offset() == 0 {
        return Ok(t.clone());
    }
    Ok(t.force_contiguous()?)
}

/// [`sdpa`] with materialized score blocks (any device, head size, or bias).
fn blocked_sdpa(q: &Tensor, k: &Tensor, v: &Tensor, bias: Option<&Tensor>, scale: f64) -> Result<Tensor> {
    let (b, h, lq, _) = q.dims4()?;
    let lk = k.dim(2)?;
    let per_head = b.saturating_mul(lq).saturating_mul(lk).max(1);
    let group = (SCORE_BLOCK / per_head).clamp(1, h);
    let bias_heads = match bias {
        Some(t) => t.dim(1)?,
        None => 1,
    };
    let mut outs = Vec::with_capacity(h.div_ceil(group));
    let mut start = 0;
    while start < h {
        let n = group.min(h - start);
        let qs = q.narrow(1, start, n)?;
        let ks = k.narrow(1, start, n)?;
        let vs = v.narrow(1, start, n)?;
        let mut att = (qs.matmul(&ks.t()?)? * scale)?;
        if let Some(bias) = bias {
            let bs = if bias_heads > 1 { bias.narrow(1, start, n)? } else { bias.clone() };
            att = att.broadcast_add(&bs)?;
        }
        let att = candle_nn::ops::softmax_last_dim(&att)?;
        outs.push(att.matmul(&vs)?);
        start += n;
    }
    Ok(Tensor::cat(&outs, 1)?)
}

/// Multi-head attention with q/k/v/o projections (`Sam3Attention`, `Sam3TrackerAttention`
/// with `internal` = hidden / downsample rate).
pub struct Attention {
    q: Linear,
    k: Linear,
    v: Linear,
    o: Linear,
    heads: usize,
    head_dim: usize,
}

impl Attention {
    pub fn new(hidden: usize, internal: usize, heads: usize, vb: VarBuilder) -> Result<Self> {
        Self::named(hidden, internal, heads, "o_proj", vb)
    }

    /// With the output projection called `out` (CLIP's `out_proj`).
    pub fn named(hidden: usize, internal: usize, heads: usize, out: &str, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            q: linear(hidden, internal, vb.pp("q_proj"))?,
            k: linear(hidden, internal, vb.pp("k_proj"))?,
            v: linear(hidden, internal, vb.pp("v_proj"))?,
            o: linear(internal, hidden, vb.pp(out))?,
            heads,
            head_dim: internal / heads,
        })
    }

    fn split(&self, x: &Tensor) -> Result<Tensor> {
        let (b, l, _) = x.dims3()?;
        Ok(x.reshape((b, l, self.heads, self.head_dim))?.transpose(1, 2)?.contiguous()?)
    }

    /// `q`, `k`, `v`: `[B, L, hidden]`; `bias` broadcastable to `[B, heads, Lq, Lk]`.
    pub fn forward(&self, q: &Tensor, k: &Tensor, v: &Tensor, bias: Option<&Tensor>) -> Result<Tensor> {
        let (b, lq, _) = q.dims3()?;
        let q = self.split(&self.q.forward(q)?)?;
        let k = self.split(&self.k.forward(k)?)?;
        let v = self.split(&self.v.forward(v)?)?;
        let o = sdpa(&q, &k, &v, bias, (self.head_dim as f64).powf(-0.5))?;
        let o = o.transpose(1, 2)?.reshape((b, lq, self.heads * self.head_dim))?;
        self.o.forward(&o)
    }
}

pub fn settle(t: &Tensor) -> Result<()> {
    Ok(t.device().synchronize()?)
}

pub fn masked_score(dtype: DType) -> f32 {
    match dtype {
        DType::F16 => -65504.0,
        DType::BF16 => -3.38e38,
        _ => f32::MIN,
    }
}

pub fn padding_bias(valid: &[bool], dtype: DType, device: &Device) -> Result<Tensor> {
    let masked = masked_score(dtype);
    let v: Vec<f32> = valid.iter().map(|&ok| if ok { 0.0 } else { masked }).collect();
    Ok(Tensor::from_vec(v, (1, 1, 1, valid.len()), device)?.to_dtype(dtype)?)
}

fn per_image(x: &Tensor, convolve: impl Fn(&Tensor) -> Result<Tensor>) -> Result<Tensor> {
    let images = x.dim(0)?;
    if images == 1 {
        return Ok(convolve(&x.squeeze(0)?)?.unsqueeze(0)?);
    }
    let outputs = (0..images).map(|i| convolve(&x.get(i)?)).collect::<Result<Vec<_>>>()?;
    Ok(Tensor::stack(&outputs, 0)?)
}

pub struct PointwiseConv {
    weight: Tensor,
    bias: Tensor,
}

impl PointwiseConv {
    pub fn new(input: usize, output: usize, vb: VarBuilder) -> Result<Self> {
        Self::from_weights(&vb.get((output, input, 1, 1), "weight")?, Some(&vb.get(output, "bias")?))
    }

    pub fn from_weights(weight: &Tensor, bias: Option<&Tensor>) -> Result<Self> {
        let (output, input, _, _) = weight.dims4()?;
        let bias = match bias {
            Some(b) => b.reshape(output)?,
            None => Tensor::zeros(output, weight.dtype(), weight.device())?,
        };
        Ok(Self { weight: weight.reshape((output, input))?.contiguous()?, bias })
    }

    pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
        per_image(x, |image| self.forward_image(image))
    }

    fn forward_image(&self, x: &Tensor) -> Result<Tensor> {
        let (c, h, w) = x.dims3()?;
        let output = self.weight.dim(0)?;
        Ok(fused::channels(&self.weight, &x.contiguous()?.reshape((c, h * w))?, &self.bias)?.reshape((output, h, w))?)
    }
}

pub struct Upsample2x2 {
    weight: Tensor,
    cell_bias: Tensor,
}

impl Upsample2x2 {
    pub fn new(input: usize, output: usize, vb: VarBuilder) -> Result<Self> {
        Self::from_weights(&vb.get((input, output, 2, 2), "weight")?, &vb.get(output, "bias")?)
    }

    pub fn from_weights(weight: &Tensor, bias: &Tensor) -> Result<Self> {
        let (input, output, _, _) = weight.dims4()?;
        Ok(Self {
            weight: weight.permute((1, 2, 3, 0))?.reshape((output * 4, input))?.contiguous()?,
            cell_bias: bias.reshape((output, 1))?.repeat((1, 4))?.reshape(output * 4)?,
        })
    }

    pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
        per_image(x, |image| self.forward_image(image))
    }

    pub fn forward_add(&self, x: &Tensor, skip: &Tensor, gelu: bool) -> Result<Tensor> {
        let (_, c, h, w) = x.dims4()?;
        let output = self.cell_bias.dim(0)? / 4;
        let cells = fused::channels(&self.weight, &x.contiguous()?.reshape((c, h * w))?, &self.cell_bias)?;
        fused::shuffle_add(&cells, skip, (output, h, w), gelu)
    }

    fn forward_image(&self, x: &Tensor) -> Result<Tensor> {
        let (c, h, w) = x.dims3()?;
        let output = self.cell_bias.dim(0)? / 4;
        let cells = fused::channels(&self.weight, &x.contiguous()?.reshape((c, h * w))?, &self.cell_bias)?.reshape((output, 2, 2, h, w))?;
        Ok(cells.permute((0, 3, 1, 4, 2))?.reshape((output, 2 * h, 2 * w))?)
    }
}

pub struct GroupNorm {
    groups: usize,
    weight: Tensor,
    bias: Tensor,
    eps: f32,
}

impl GroupNorm {
    pub fn new(groups: usize, channels: usize, eps: f32, vb: VarBuilder) -> Result<Self> {
        Self::from_weights(groups, &vb.get(channels, "weight")?, &vb.get(channels, "bias")?, eps)
    }

    pub fn from_weights(groups: usize, weight: &Tensor, bias: &Tensor, eps: f32) -> Result<Self> {
        let channels = weight.dims1()?;
        if groups == 0 || channels % groups != 0 {
            return Err(crate::Error::Model(format!("{groups} groups do not divide {channels} channels")));
        }
        Ok(Self { groups, weight: weight.reshape((1, channels, 1, 1))?, bias: bias.reshape((1, channels, 1, 1))?, eps })
    }

    pub fn forward_relu(&self, x: &Tensor) -> Result<Tensor> {
        let (_, _, h, w) = x.dims4()?;
        fused::channel_affine_relu(&self.normalized(x)?, &self.weight, &self.bias, h * w)
    }

    fn normalized(&self, x: &Tensor) -> Result<Tensor> {
        let (b, c, h, w) = x.dims4()?;
        let span = c / self.groups * h * w;
        let unit = Tensor::ones(span, x.dtype(), x.device())?;
        let zero = Tensor::zeros(span, x.dtype(), x.device())?;
        let normed = candle_nn::ops::layer_norm(&x.reshape((b, self.groups, span))?, &unit, &zero, self.eps)?;
        Ok(normed.reshape((b, c, h, w))?)
    }
}

pub struct Conv3x3 {
    taps: Vec<Tensor>,
    bias: Tensor,
    unbiased: Tensor,
}

impl Conv3x3 {
    pub fn new(input: usize, output: usize, vb: VarBuilder) -> Result<Self> {
        Self::from_weights(&vb.get((output, input, 3, 3), "weight")?, Some(&vb.get(output, "bias")?))
    }

    pub fn from_weights(weight: &Tensor, bias: Option<&Tensor>) -> Result<Self> {
        let (output, input, _, _) = weight.dims4()?;
        let taps = (0..9)
            .map(|tap| Ok(weight.narrow(2, tap / 3, 1)?.narrow(3, tap % 3, 1)?.reshape((output, input))?.contiguous()?))
            .collect::<Result<_>>()?;
        let unbiased = Tensor::zeros(output, weight.dtype(), weight.device())?;
        let bias = match bias {
            Some(b) => b.reshape(output)?,
            None => unbiased.clone(),
        };
        Ok(Self { taps, bias, unbiased })
    }

    pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
        per_image(x, |image| self.forward_image(image))
    }

    fn forward_image(&self, x: &Tensor) -> Result<Tensor> {
        let (_, h, w) = x.dims3()?;
        let row = w + 2;
        let span = h * row;
        let pixels = fused::padded_rows(x)?;
        let mut sum: Option<Tensor> = None;
        for (tap, weight) in self.taps.iter().enumerate() {
            let shifted = pixels.narrow(0, (tap / 3) * row + tap % 3, span)?;
            let next = match &sum {
                Some(s) => fused::linear(&shifted, weight, &self.unbiased, Epilogue::Residual(s))?,
                None => fused::linear(&shifted, weight, &self.unbiased, Epilogue::Bias)?,
            };
            if tap % 3 == 2 {
                settle(&next)?;
            }
            sum = Some(next);
        }
        let sum = sum.ok_or_else(|| crate::Error::Model("3 × 3 convolution without taps".into()))?;
        fused::rows_to_channels(&sum, &self.bias, h, w)
    }
}

/// `Sam3MLP`: fc1 → activation → fc2.
pub struct Mlp {
    fc1: Linear,
    fc2: Linear,
    gelu: bool,
}

impl Mlp {
    pub fn new(hidden: usize, inter: usize, gelu: bool, vb: VarBuilder) -> Result<Self> {
        Ok(Self { fc1: linear(hidden, inter, vb.pp("fc1"))?, fc2: linear(inter, hidden, vb.pp("fc2"))?, gelu })
    }

    pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let x = if self.gelu { self.fc1.forward_gelu(x)? } else { self.fc1.forward_relu(x)? };
        self.fc2.forward(&x)
    }
}

/// `Sam3DecoderMLP`: `layer1 … layerN` with ReLU between (2 or 3 layers).
pub struct DecoderMlp {
    layers: Vec<Linear>,
}

impl DecoderMlp {
    pub fn new(input: usize, hidden: usize, output: usize, n: usize, vb: VarBuilder) -> Result<Self> {
        let mut layers = Vec::with_capacity(n);
        for i in 0..n {
            let (a, b) = (if i == 0 { input } else { hidden }, if i + 1 == n { output } else { hidden });
            layers.push(linear(a, b, vb.pp(format!("layer{}", i + 1)))?);
        }
        Ok(Self { layers })
    }

    pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let mut x = x.clone();
        for (i, l) in self.layers.iter().enumerate() {
            x = if i + 1 < self.layers.len() { l.forward_relu(&x)? } else { l.forward(&x)? };
        }
        Ok(x)
    }
}

/// `Sam3TrackerFeedForward`: proj_in → act → (layers.i → act)* → proj_out (→ sigmoid).
pub struct FeedForward {
    proj_in: Linear,
    layers: Vec<Linear>,
    proj_out: Linear,
    sigmoid: bool,
}

impl FeedForward {
    pub fn new(input: usize, hidden: usize, output: usize, n: usize, sigmoid: bool, vb: VarBuilder) -> Result<Self> {
        let mut layers = Vec::new();
        for i in 0..n.saturating_sub(2) {
            layers.push(linear(hidden, hidden, vb.pp(format!("layers.{i}")))?);
        }
        Ok(Self { proj_in: linear(input, hidden, vb.pp("proj_in"))?, layers, proj_out: linear(hidden, output, vb.pp("proj_out"))?, sigmoid })
    }

    pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let mut x = self.proj_in.forward_relu(x)?;
        for l in &self.layers {
            x = l.forward_relu(&x)?;
        }
        let x = self.proj_out.forward(&x)?;
        Ok(if self.sigmoid { candle_nn::ops::sigmoid(&x)? } else { x })
    }
}

/// Layer norm over the channel axis of an NCHW tensor (`Sam3TrackerLayerNorm`, channels_first).
pub fn ln_channels(x: &Tensor, norm: &LayerNorm) -> Result<Tensor> {
    let x = x.permute((0, 2, 3, 1))?;
    Ok(norm.forward(&x)?.permute((0, 3, 1, 2))?.contiguous()?)
}

/// The DETR sine embedding of an `h × w` grid, normalized (`Sam3SinePositionEmbedding` with
/// `normalize=True`, scale 2π): `[1, 2·feats, h, w]`, y features first.
pub fn sine_grid(h: usize, w: usize, feats: usize, device: &Device) -> Result<Tensor> {
    let scale = 2.0 * std::f64::consts::PI;
    let dim_t: Vec<f64> = (0..feats).map(|i| 10000f64.powf(2.0 * (i / 2) as f64 / feats as f64)).collect();
    let mut out = vec![0f32; 2 * feats * h * w];
    for y in 0..h {
        let ye = (y + 1) as f64 / (h as f64 + 1e-6) * scale;
        for x in 0..w {
            let xe = (x + 1) as f64 / (w as f64 + 1e-6) * scale;
            for (i, d) in dim_t.iter().enumerate() {
                let (py, px) = (ye / d, xe / d);
                let (vy, vx) = if i % 2 == 0 { (py.sin(), px.sin()) } else { (py.cos(), px.cos()) };
                if let Some(v) = out.get_mut((i * h + y) * w + x) {
                    *v = vy as f32;
                }
                if let Some(v) = out.get_mut(((feats + i) * h + y) * w + x) {
                    *v = vx as f32;
                }
            }
        }
    }
    Ok(Tensor::from_vec(out, (1, 2 * feats, h, w), device)?)
}

/// `inverse_sigmoid` with the reference's clamping (eps 1e-3).
pub fn inverse_sigmoid(x: &Tensor) -> Result<Tensor> {
    let x = x.clamp(0f32, 1f32)?;
    let x1 = x.clamp(1e-3f32, f32::MAX)?;
    let x2 = (1.0 - &x)?.clamp(1e-3f32, f32::MAX)?;
    Ok((x1 / x2)?.log()?)
}

/// `[..., 4]` boxes (cx, cy, w, h) → (x0, y0, x1, y1).
pub fn cxcywh_to_xyxy(b: &Tensor) -> Result<Tensor> {
    let cx = b.narrow(D::Minus1, 0, 1)?;
    let cy = b.narrow(D::Minus1, 1, 1)?;
    let w = (b.narrow(D::Minus1, 2, 1)? * 0.5)?;
    let h = (b.narrow(D::Minus1, 3, 1)? * 0.5)?;
    Ok(Tensor::cat(&[(&cx - &w)?, (&cy - &h)?, (&cx + &w)?, (&cy + &h)?], D::Minus1)?)
}

/// A tensor's values as `f32` on the CPU.
pub fn to_vec(t: &Tensor) -> Result<Vec<f32>> {
    Ok(t.to_dtype(DType::F32)?.flatten_all()?.to_vec1::<f32>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(shape: (usize, usize, usize, usize), device: &Device) -> Tensor {
        Tensor::randn(0f32, 1f32, shape, device).unwrap()
    }

    fn max_diff(a: &Tensor, b: &Tensor) -> f32 {
        to_vec(a).unwrap().iter().zip(to_vec(b).unwrap()).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn fused_attention_matches_the_blocked_scores() {
        let Ok(device) = Device::new_metal(0) else { return };
        for (b, h, lq, lk, d) in [(9, 16, 576, 576, 64), (1, 16, 5184, 5184, 64), (1, 8, 5184, 5184, 32), (1, 8, 201, 201, 32), (1, 8, 9, 40, 32)] {
            let (q, k, v) = (random((b, h, lq, d), &device), random((b, h, lk, d), &device), random((b, h, lk, d), &device));
            let scale = (d as f64).powf(-0.5);
            assert!(fused(&q, &k, &v, None).unwrap());
            let diff = max_diff(&sdpa(&q, &k, &v, None, scale).unwrap(), &blocked_sdpa(&q, &k, &v, None, scale).unwrap());
            assert!(diff < 1e-4, "{b}×{h}×{lq}×{lk}×{d}: {diff}");
        }
    }

    fn conv_parity(device: &Device) {
        for (b, cin, cout, h, w) in [(1, 16, 24, 13, 17), (2, 8, 8, 5, 5), (1, 256, 256, 72, 72)] {
            let x = Tensor::randn(0f32, 1f32, (b, cin, h, w), device).unwrap();
            let bias = Tensor::randn(0f32, 1f32, cout, device).unwrap();
            let scale = 1.0 / ((cin * 9) as f64).sqrt();
            let w3 = (Tensor::randn(0f32, 1f32, (cout, cin, 3, 3), device).unwrap() * scale).unwrap();
            let reference = candle_nn::Conv2d::new(w3.clone(), Some(bias.clone()), candle_nn::Conv2dConfig { padding: 1, ..Default::default() });
            let diff = max_diff(&reference.forward(&x).unwrap(), &Conv3x3::from_weights(&w3, Some(&bias)).unwrap().forward(&x).unwrap());
            assert!(diff < 1e-4, "3 × 3 {b}×{cin}→{cout} at {h}×{w} on {device:?}: {diff}");
            let w1 = (Tensor::randn(0f32, 1f32, (cout, cin, 1, 1), device).unwrap() * scale).unwrap();
            let reference = candle_nn::Conv2d::new(w1.clone(), Some(bias.clone()), candle_nn::Conv2dConfig::default());
            let diff = max_diff(&reference.forward(&x).unwrap(), &PointwiseConv::from_weights(&w1, Some(&bias)).unwrap().forward(&x).unwrap());
            assert!(diff < 1e-4, "1 × 1 {b}×{cin}→{cout} at {h}×{w} on {device:?}: {diff}");
        }
    }

    fn group_norm_parity(device: &Device) {
        let x = (Tensor::randn(0f32, 1f32, (1, 32, 19, 23), device).unwrap() * 3.0).unwrap().affine(1.0, 0.5).unwrap();
        let weight = Tensor::randn(0f32, 1f32, 32, device).unwrap();
        let bias = Tensor::randn(0f32, 1f32, 32, device).unwrap();
        let reference = candle_nn::GroupNorm::new(weight.clone(), bias.clone(), 32, 8, 1e-5).unwrap();
        let ours = GroupNorm::from_weights(8, &weight, &bias, 1e-5).unwrap();
        let diff = max_diff(&reference.forward(&x).unwrap().relu().unwrap(), &ours.forward_relu(&x).unwrap());
        assert!(diff < 1e-4, "{device:?}: {diff}");
    }

    #[test]
    fn fused_group_norm_matches_candle_group_norm_then_relu() {
        group_norm_parity(&Device::Cpu);
        if let Ok(device) = Device::new_metal(0) {
            group_norm_parity(&device);
        }
    }

    fn upsample_parity(device: &Device) {
        for (b, cin, cout, h, w) in [(1, 16, 8, 5, 7), (2, 6, 4, 3, 3), (1, 1024, 512, 72, 72)] {
            let x = Tensor::randn(0f32, 1f32, (b, cin, h, w), device).unwrap();
            let weight = (Tensor::randn(0f32, 1f32, (cin, cout, 2, 2), device).unwrap() / (cin as f64).sqrt()).unwrap();
            let bias = Tensor::randn(0f32, 1f32, cout, device).unwrap();
            let reference = candle_nn::ConvTranspose2d::new(weight.clone(), Some(bias.clone()), candle_nn::ConvTranspose2dConfig { stride: 2, ..Default::default() });
            let diff = max_diff(&reference.forward(&x).unwrap(), &Upsample2x2::from_weights(&weight, &bias).unwrap().forward(&x).unwrap());
            assert!(diff < 1e-4, "{b}×{cin}→{cout} at {h}×{w} on {device:?}: {diff}");
        }
    }

    #[test]
    fn matrix_product_upsampling_matches_candle_transposed_convolution() {
        upsample_parity(&Device::Cpu);
        if let Ok(device) = Device::new_metal(0) {
            upsample_parity(&device);
        }
    }

    #[test]
    fn matrix_product_convolutions_match_candle_conv2d() {
        conv_parity(&Device::Cpu);
        if let Ok(device) = Device::new_metal(0) {
            conv_parity(&device);
        }
    }

    #[test]
    fn half_precision_3x3_convolution_tracks_full_precision() {
        let Ok(device) = Device::new_metal(0) else { return };
        let x = Tensor::randn(0f32, 1f32, (1, 256, 72, 72), &device).unwrap();
        let w = (Tensor::randn(0f32, 1f32, (256, 256, 3, 3), &device).unwrap() / 48.0).unwrap();
        let bias = Tensor::randn(0f32, 1f32, 256, &device).unwrap();
        let full = Conv3x3::from_weights(&w, Some(&bias)).unwrap().forward(&x).unwrap();
        let half = Conv3x3::from_weights(&w.to_dtype(DType::F16).unwrap(), Some(&bias.to_dtype(DType::F16).unwrap()))
            .unwrap()
            .forward(&x.to_dtype(DType::F16).unwrap())
            .unwrap();
        assert_eq!(half.dtype(), DType::F16);
        let diff = max_diff(&full, &half);
        assert!(diff < 2e-2, "{diff}");
    }

    #[test]
    fn fused_attention_reads_views_that_start_inside_their_buffer() {
        let Ok(device) = Device::new_metal(0) else { return };
        let packed = Tensor::randn(0f32, 1f32, (3, 2, 4, 64, 32), &device).unwrap();
        let (q, k, v) = (packed.get(0).unwrap(), packed.get(1).unwrap(), packed.get(2).unwrap());
        let separate = |t: &Tensor| Tensor::from_vec(to_vec(t).unwrap(), t.dims(), &device).unwrap();
        let diff = max_diff(&sdpa(&q, &k, &v, None, 0.2).unwrap(), &sdpa(&separate(&q), &separate(&k), &separate(&v), None, 0.2).unwrap());
        assert!(diff < 1e-5, "{diff}");
    }

    #[test]
    fn short_biased_or_odd_attention_stays_blocked() {
        let Ok(device) = Device::new_metal(0) else { return };
        let q = random((1, 8, 7, 32), &device);
        let k = random((1, 8, 5184, 32), &device);
        assert!(!fused(&q, &k, &k, None).unwrap());
        let q = random((1, 8, 64, 16), &device);
        let k = random((1, 8, 64, 16), &device);
        assert!(!fused(&q, &k, &k, None).unwrap());
        let q = random((1, 8, 64, 32), &device);
        let bias = Tensor::zeros((1, 1, 1, 64), candle_core::DType::F32, &device).unwrap();
        assert!(!fused(&q, &q, &q, Some(&bias)).unwrap());
        assert!(!fused(&q.to_device(&Device::Cpu).unwrap(), &q.to_device(&Device::Cpu).unwrap(), &q.to_device(&Device::Cpu).unwrap(), None).unwrap());
    }
}
