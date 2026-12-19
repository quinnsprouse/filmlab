//! Point prompts (SAM 3's interactive "tracker" head, SAM 2 style): a prompt encoder for
//! positive/negative clicks and a two-way-transformer mask decoder over the image features.
//!
//! Modified work (Apache License 2.0, §4(b)): ported by the LightCraft contributors in 2026 from
//! the Python/PyTorch SAM 3 code of Hugging Face Transformers (`models/sam3_tracker/modeling_sam3_tracker.py`), Copyright The HuggingFace
//! Team and Meta Platforms, Inc.; translated to Rust on candle and restructured. See NOTICE.

use candle_core::{DType, Device, IndexOp, Module, Tensor};
use candle_nn::{LayerNorm, VarBuilder};

use crate::fused;
use crate::nn::{Attention, FeedForward, PointwiseConv, TORCH_LN_EPS, Upsample2x2, ln};
use crate::vit::{GRID, IMAGE};
use crate::{Result, nn::to_vec};

const HIDDEN: usize = 256;
const MASK_TOKENS: usize = 4;
const UP_LN_EPS: f64 = 1e-6;
/// Low-resolution mask side (4 × the 72 grid).
pub const LOW_RES: usize = 288;

/// The image features the decoder needs, computed once per image.
pub struct Features {
    /// Level 2 (72 × 72, 256 channels) plus the no-mask embedding, as decoder keys `[1, 5184, 256]`.
    pub keys: Tensor,
    /// Level 2's height and width.
    pub grid: (usize, usize),
    /// `conv_s0`(level 0): `[1, 32, 288, 288]`.
    pub s0: Tensor,
    /// `conv_s1`(level 1): `[1, 64, 144, 144]`.
    pub s1: Tensor,
}

/// One click: position normalized to the image (0..1), and whether it includes or excludes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Click {
    pub x: f32,
    pub y: f32,
    pub positive: bool,
}

/// A predicted mask: 288 × 288 logits over the (squared) model input, and its quality.
#[derive(Clone, Debug)]
pub struct Prediction {
    pub logits: Vec<f32>,
    pub iou: f32,
    pub object_score: f32,
}

#[derive(Clone, Debug)]
pub struct MultiPrediction {
    pub best: usize,
    pub candidates: Vec<Prediction>,
}

/// Random-Fourier positional encoding of points normalized to 0..1 (`Sam3TrackerPositionalEmbedding`).
struct Fourier {
    pe: Vec<f32>, // [2, 128]
}

impl Fourier {
    fn encode(&self, x: f32, y: f32) -> Vec<f32> {
        let half = self.pe.len() / 2;
        let (cx, cy) = (2.0 * x - 1.0, 2.0 * y - 1.0);
        let proj: Vec<f32> = (0..half)
            .map(|i| {
                let a = cx * self.pe.get(i).copied().unwrap_or(0.0) + cy * self.pe.get(half + i).copied().unwrap_or(0.0);
                2.0 * std::f32::consts::PI * a
            })
            .collect();
        proj.iter().map(|a| a.sin()).chain(proj.iter().map(|a| a.cos())).collect()
    }
}

struct TwoWayBlock {
    self_attn: Attention,
    ln1: LayerNorm,
    t2i: Attention,
    ln2: LayerNorm,
    mlp: FeedForward,
    ln3: LayerNorm,
    ln4: LayerNorm,
    i2t: Attention,
    skip_first_pe: bool,
}

/// `Sam3TrackerAttention` on `[1, L, C]` (the point batch of one is folded away).
fn attn(a: &Attention, q: &Tensor, k: &Tensor, v: &Tensor) -> Result<Tensor> {
    a.forward(q, k, v, None)
}

impl TwoWayBlock {
    fn forward(&self, queries: &Tensor, keys: &Tensor, qpe: &Tensor, kpe: &Tensor) -> Result<(Tensor, Tensor)> {
        let queries = if self.skip_first_pe {
            attn(&self.self_attn, queries, queries, queries)?
        } else {
            let q = (queries + qpe)?;
            (queries + attn(&self.self_attn, &q, &q, queries)?)?
        };
        let queries = self.ln1.forward(&queries)?;
        let (q, k) = ((&queries + qpe)?, (keys + kpe)?);
        let queries = self.ln2.forward(&(&queries + attn(&self.t2i, &q, &k, keys)?)?)?;
        let queries = self.ln3.forward(&(&queries + self.mlp.forward(&queries)?)?)?;
        let (q, k) = ((&queries + qpe)?, (keys + kpe)?);
        let keys = self.ln4.forward(&(keys + attn(&self.i2t, &k, &q, &queries)?)?)?;
        Ok((queries, keys))
    }
}

pub struct Tracker {
    device: Device,
    dtype: DType,
    point_pe: Fourier,
    image_pe: Tensor,
    point_embed: Vec<f32>,
    not_a_point: Vec<f32>,
    no_mask: Tensor,
    conv_s0: PointwiseConv,
    conv_s1: PointwiseConv,
    output_tokens: Tensor,
    blocks: Vec<TwoWayBlock>,
    final_t2i: Attention,
    ln_final: LayerNorm,
    up1: Upsample2x2,
    up_norm_weight: Tensor,
    up_norm_bias: Tensor,
    up2: Upsample2x2,
    hyper: Vec<FeedForward>,
    iou_head: FeedForward,
    obj_head: FeedForward,
}

fn best_candidate(iou: &[f32]) -> usize {
    (1..MASK_TOKENS).max_by(|a, b| iou.get(*a).partial_cmp(&iou.get(*b)).unwrap_or(std::cmp::Ordering::Equal)).unwrap_or(1)
}

fn read_vec(vb: &VarBuilder, shape: (usize, usize), name: &str) -> Result<Vec<f32>> {
    to_vec(&vb.get(shape, name)?)
}

impl Tracker {
    /// `vb` at `tracker_model`.
    pub fn new(vb: VarBuilder) -> Result<Self> {
        let device = vb.device().clone();
        let dtype = vb.dtype();
        let full = vb.to_dtype(DType::F32);
        let pe = vb.pp("prompt_encoder");
        let pe_full = full.pp("prompt_encoder");
        let md = vb.pp("mask_decoder");
        let md_full = full.pp("mask_decoder");
        let image_fourier = Fourier { pe: read_vec(&full, (2, HIDDEN / 2), "shared_image_embedding.positional_embedding")? };
        // image-wide positional embedding: pixel centres of the 72 × 72 grid
        let mut grid = Vec::with_capacity(GRID * GRID * HIDDEN);
        for r in 0..GRID {
            for c in 0..GRID {
                grid.extend(image_fourier.encode((c as f32 + 0.5) / GRID as f32, (r as f32 + 0.5) / GRID as f32));
            }
        }
        let image_pe = Tensor::from_vec(grid, (1, GRID * GRID, HIDDEN), &device)?.to_dtype(dtype)?;
        let t = md.pp("transformer");
        let mut blocks = Vec::new();
        for i in 0..2 {
            let b = t.pp(format!("layers.{i}"));
            blocks.push(TwoWayBlock {
                self_attn: Attention::new(HIDDEN, HIDDEN, 8, b.pp("self_attn"))?,
                ln1: ln(HIDDEN, TORCH_LN_EPS, b.pp("layer_norm1"))?,
                t2i: Attention::new(HIDDEN, HIDDEN / 2, 8, b.pp("cross_attn_token_to_image"))?,
                ln2: ln(HIDDEN, TORCH_LN_EPS, b.pp("layer_norm2"))?,
                mlp: FeedForward::new(HIDDEN, 2048, HIDDEN, 2, false, b.pp("mlp"))?,
                ln3: ln(HIDDEN, TORCH_LN_EPS, b.pp("layer_norm3"))?,
                ln4: ln(HIDDEN, TORCH_LN_EPS, b.pp("layer_norm4"))?,
                i2t: Attention::new(HIDDEN, HIDDEN / 2, 8, b.pp("cross_attn_image_to_token"))?,
                skip_first_pe: i == 0,
            });
        }
        let output_tokens = Tensor::cat(
            &[
                md.get((1, HIDDEN), "obj_score_token.weight")?,
                md.get((1, HIDDEN), "iou_token.weight")?,
                md.get((MASK_TOKENS, HIDDEN), "mask_tokens.weight")?,
            ],
            0,
        )?;
        Ok(Self {
            point_pe: Fourier { pe: read_vec(&pe_full, (2, HIDDEN / 2), "shared_embedding.positional_embedding")? },
            image_pe,
            point_embed: read_vec(&pe_full, (4, HIDDEN), "point_embed.weight")?,
            not_a_point: read_vec(&pe_full, (1, HIDDEN), "not_a_point_embed.weight")?,
            no_mask: pe.get((1, HIDDEN), "no_mask_embed.weight")?.reshape((1, HIDDEN, 1, 1))?,
            conv_s0: PointwiseConv::new(HIDDEN, HIDDEN / 8, md.pp("conv_s0"))?,
            conv_s1: PointwiseConv::new(HIDDEN, HIDDEN / 4, md.pp("conv_s1"))?,
            output_tokens,
            blocks,
            final_t2i: Attention::new(HIDDEN, HIDDEN / 2, 8, t.pp("final_attn_token_to_image"))?,
            ln_final: ln(HIDDEN, TORCH_LN_EPS, t.pp("layer_norm_final_attn"))?,
            up1: Upsample2x2::new(HIDDEN, HIDDEN / 4, md.pp("upscale_conv1"))?,
            up_norm_weight: md.get(HIDDEN / 4, "upscale_layer_norm.weight")?,
            up_norm_bias: md.get(HIDDEN / 4, "upscale_layer_norm.bias")?,
            up2: Upsample2x2::new(HIDDEN / 4, HIDDEN / 8, md.pp("upscale_conv2"))?,
            hyper: (0..MASK_TOKENS)
                .map(|i| FeedForward::new(HIDDEN, HIDDEN, HIDDEN / 8, 3, false, md.pp(format!("output_hypernetworks_mlps.{i}"))))
                .collect::<Result<_>>()?,
            iou_head: FeedForward::new(HIDDEN, HIDDEN, MASK_TOKENS, 3, true, md_full.pp("iou_prediction_head"))?,
            obj_head: FeedForward::new(HIDDEN, HIDDEN, 1, 3, false, md_full.pp("pred_obj_score_head"))?,
            device,
            dtype,
        })
    }

    /// The decoder's image features from the tracker neck's levels (288, 144, 72 per side).
    pub fn features(&self, levels: &[Tensor]) -> Result<Features> {
        let [l0, l1, l2, ..] = levels else { return Err(crate::Error::Model("tracker needs three feature levels".into())) };
        let image = l2.to_dtype(self.dtype)?.broadcast_add(&self.no_mask)?;
        let (_, _, h, w) = image.dims4()?;
        let keys = image.flatten_from(2)?.transpose(1, 2)?.contiguous()?;
        Ok(Features { keys, grid: (h, w), s0: self.conv_s0.forward(&l0.to_dtype(self.dtype)?)?, s1: self.conv_s1.forward(&l1.to_dtype(self.dtype)?)? })
    }

    /// Sparse prompt embeddings for clicks and an optional normalized box `[x0, y0, x1, y1]`.
    fn embed_prompts(&self, clicks: &[Click], box_rect: Option<[f32; 4]>) -> Result<Tensor> {
        let count = clicks.len() + if box_rect.is_some() { 2 } else { 1 };
        let mut rows = Vec::with_capacity(count * HIDDEN);
        let mut push_point = |x: f32, y: f32, label: usize| {
            let (sx, sy) = ((x * IMAGE as f32 + 0.5) / IMAGE as f32, (y * IMAGE as f32 + 0.5) / IMAGE as f32);
            let e = self.point_pe.encode(sx, sy);
            rows.extend(e.iter().enumerate().map(|(i, v)| v + self.point_embed.get(label * HIDDEN + i).copied().unwrap_or(0.0)));
        };
        for c in clicks {
            push_point(c.x, c.y, usize::from(c.positive));
        }
        if let Some([x0, y0, x1, y1]) = box_rect {
            push_point(x0.min(x1), y0.min(y1), 2);
            push_point(x0.max(x1), y0.max(y1), 3);
        } else {
            rows.extend_from_slice(&self.not_a_point);
        }
        Ok(Tensor::from_vec(rows, (1, count, HIDDEN), &self.device)?.to_dtype(self.dtype)?)
    }

    fn decode_masks(&self, f: &Features, clicks: &[Click], box_rect: Option<[f32; 4]>) -> Result<(Tensor, Vec<f32>, f32)> {
        let sparse = self.embed_prompts(clicks, box_rect)?;
        let tokens = Tensor::cat(&[self.output_tokens.unsqueeze(0)?, sparse], 1)?;
        let (b, _, c) = f.keys.dims3()?;
        let (h, w) = f.grid;
        let (mut q, mut k) = (tokens.clone(), f.keys.clone());
        for blk in &self.blocks {
            (q, k) = blk.forward(&q, &k, &tokens, &self.image_pe)?;
        }
        let qf = (&q + &tokens)?;
        let kf = (&k + &self.image_pe)?;
        let q = self.ln_final.forward(&(&q + attn(&self.final_t2i, &qf, &kf, &k)?)?)?;
        let iou_token = q.i((.., 1, ..))?.to_dtype(DType::F32)?;
        let object_token = q.i((.., 0, ..))?.to_dtype(DType::F32)?;
        let image = k.transpose(1, 2)?.reshape((b, c, h, w))?;
        let up = self.up1.forward_add(&image, &f.s1, false)?;
        let up = fused::channel_norm_gelu(&up, &self.up_norm_weight, &self.up_norm_bias, UP_LN_EPS)?;
        let up = self.up2.forward_add(&up, &f.s0, true)?;
        let (_, uc, uh, uw) = up.dims4()?;
        let hyper = (0..MASK_TOKENS)
            .map(|i| self.hyper.get(i).map_or(Err(crate::Error::Model("hypernetwork".into())), |m| m.forward(&q.i((.., 2 + i, ..))?)))
            .collect::<Result<Vec<_>>>()?;
        let hyper = Tensor::stack(&hyper, 1)?;
        let masks = hyper.matmul(&up.reshape((b, uc, uh * uw))?)?.reshape((b, MASK_TOKENS, uh, uw))?;
        let scores = Tensor::cat(&[self.iou_head.forward(&iou_token)?.flatten_all()?, self.obj_head.forward(&object_token)?.flatten_all()?], 0)?;
        let mut iou = to_vec(&scores)?;
        let object_score = iou.pop().unwrap_or(0.0);
        Ok((masks, iou, object_score))
    }

    pub fn predict_quantized(&self, f: &Features, click: Click) -> Result<Vec<u8>> {
        let (masks, iou, _) = self.decode_masks(f, &[click], None)?;
        let probability = candle_nn::ops::sigmoid(&masks.i((0, best_candidate(&iou)))?.to_dtype(DType::F32)?)?;
        Ok(probability.affine(255.0, 0.5)?.to_dtype(DType::U8)?.flatten_all()?.to_vec1::<u8>()?)
    }

    pub fn predict(&self, f: &Features, clicks: &[Click], box_rect: Option<[f32; 4]>, multimask: bool) -> Result<Prediction> {
        let (masks, iou, object_score) = self.decode_masks(f, clicks, box_rect)?;
        let pick = |i: usize| -> Result<Prediction> {
            Ok(Prediction { logits: to_vec(&masks.i((0, i))?)?, iou: iou.get(i).copied().unwrap_or(0.0), object_score })
        };
        if multimask {
            return pick(best_candidate(&iou));
        }
        let single = to_vec(&masks.i((0, 0))?)?;
        let inter = single.iter().filter(|&&v| v > 0.05).count();
        let union = single.iter().filter(|&&v| v > -0.05).count();
        let stability = if union > 0 { inter as f32 / union as f32 } else { 1.0 };
        if stability >= 0.98 { Ok(Prediction { logits: single, iou: iou.first().copied().unwrap_or(0.0), object_score }) } else { pick(best_candidate(&iou)) }
    }

    pub fn predict_multi(&self, f: &Features, clicks: &[Click]) -> Result<MultiPrediction> {
        let (masks, iou, object_score) = self.decode_masks(f, clicks, None)?;
        let (_, _, uh, uw) = masks.dims4()?;
        let all = to_vec(&masks.i((0, 1..MASK_TOKENS))?)?;
        let mut items: Vec<(usize, usize, Prediction)> = all
            .chunks_exact(uh * uw)
            .zip(1..MASK_TOKENS)
            .map(|(logits, i)| {
                let area = logits.iter().filter(|&&v| v > 0.0).count();
                (i, area, Prediction { logits: logits.to_vec(), iou: iou.get(i).copied().unwrap_or(0.0), object_score })
            })
            .collect();
        let best_raw = best_candidate(&iou);
        items.sort_by_key(|(_, area, _)| *area);
        let best = items.iter().position(|(idx, _, _)| *idx == best_raw).unwrap_or(0);
        let candidates = items.into_iter().map(|(_, _, pred)| pred).collect();
        Ok(MultiPrediction { best, candidates })
    }
}
