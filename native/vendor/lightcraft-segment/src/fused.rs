use candle_core::{DType, Tensor};

use crate::Result;

pub struct Rope {
    cos: Tensor,
    sin: Tensor,
    packed: Tensor,
}

impl Rope {
    pub fn new(cos: Tensor, sin: Tensor) -> Result<Self> {
        let packed = Tensor::stack(&[&cos, &sin], 0)?;
        Ok(Self { cos, sin, packed })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HeadLayout {
    pub side: usize,
    pub window: usize,
    pub heads: usize,
    pub head_dim: usize,
}

impl HeadLayout {
    fn hidden(&self) -> usize {
        self.heads * self.head_dim
    }

    fn windows_across(&self) -> usize {
        self.side / self.window
    }

    fn windows(&self) -> usize {
        self.windows_across() * self.windows_across()
    }

    fn length(&self) -> usize {
        self.window * self.window
    }
}

#[derive(Clone, Copy)]
pub enum Epilogue<'a> {
    Bias,
    Gelu,
    Relu,
    Residual(&'a Tensor),
}

fn runs_fused(x: &Tensor) -> bool {
    x.device().is_metal() && matches!(x.dtype(), DType::F16 | DType::F32)
}

pub fn linear(x: &Tensor, weight: &Tensor, bias: &Tensor, epilogue: Epilogue) -> Result<Tensor> {
    let dims = x.dims();
    let (lead, inner) = dims.split_at(dims.len().saturating_sub(1));
    let rows = lead.iter().product::<usize>();
    let mut shape = lead.to_vec();
    shape.push(weight.dim(0)?);
    let flat = x.contiguous()?.reshape((rows, inner.iter().product::<usize>()))?;
    #[cfg(target_os = "macos")]
    if let Some(y) = metal::linear(&flat, weight, bias, epilogue, &shape)? {
        return Ok(y.reshape(shape)?);
    }
    let y = flat.matmul(&weight.t()?)?.reshape(shape)?;
    match epilogue {
        Epilogue::Bias => add_bias(&y, bias),
        Epilogue::Gelu => add_bias_gelu(&y, bias),
        Epilogue::Relu => add_bias_relu(&y, bias),
        Epilogue::Residual(residual) => add_bias_residual(&y, bias, residual),
    }
}

pub fn channels(weight: &Tensor, x: &Tensor, bias: &Tensor) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if let Some(y) = metal::channels(weight, x, bias)? {
        return Ok(y);
    }
    let n = x.dim(1)?;
    channel_bias(&weight.matmul(x)?, &bias.reshape((bias.elem_count(), 1))?, n)
}

pub fn add_bias(x: &Tensor, bias: &Tensor) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(x) {
        return metal::columns("add_bias", x, bias, None);
    }
    Ok(x.broadcast_add(bias)?)
}

pub fn add_bias_gelu(x: &Tensor, bias: &Tensor) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(x) {
        return metal::columns("add_bias_gelu", x, bias, None);
    }
    Ok(x.broadcast_add(bias)?.gelu_erf()?)
}

pub fn add_bias_relu(x: &Tensor, bias: &Tensor) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(x) {
        return metal::columns("add_bias_relu", x, bias, None);
    }
    Ok(x.broadcast_add(bias)?.relu()?)
}

pub fn add_bias_residual(x: &Tensor, bias: &Tensor, residual: &Tensor) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(x) {
        return metal::columns("add_bias_residual", x, bias, Some(residual));
    }
    Ok((residual + x.broadcast_add(bias)?)?)
}

pub fn box_bias(rows: &Tensor, columns: &Tensor, dtype: DType) -> Result<Tensor> {
    let (queries, side, heads) = rows.dims3()?;
    #[cfg(target_os = "macos")]
    if rows.device().is_metal() && matches!(dtype, DType::F16 | DType::F32) {
        return metal::box_bias(rows, columns, dtype, (queries, side, heads));
    }
    let m = rows.unsqueeze(2)?.broadcast_add(&columns.unsqueeze(1)?)?;
    let m = m.reshape((queries, side * side, heads))?.permute((2, 0, 1))?.pad_with_zeros(1, 1, 0)?;
    Ok(m.unsqueeze(0)?.contiguous()?.to_dtype(dtype)?)
}

pub fn channel_bias(x: &Tensor, bias: &Tensor, plane: usize) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(x) {
        return metal::planes("channel_bias", x, &[bias], plane);
    }
    Ok(x.broadcast_add(bias)?)
}

pub fn channel_affine_relu(x: &Tensor, scale: &Tensor, shift: &Tensor, plane: usize) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(x) {
        return metal::planes("channel_affine_relu", x, &[scale, shift], plane);
    }
    Ok(x.broadcast_mul(scale)?.broadcast_add(shift)?.relu()?)
}

pub fn padded_rows(x: &Tensor) -> Result<Tensor> {
    let (c, h, w) = x.dims3()?;
    #[cfg(target_os = "macos")]
    if runs_fused(x) {
        return metal::image("padded_rows", &[x], (c, h, w), ((h + 3) * (w + 2), c).into());
    }
    Ok(x.pad_with_zeros(1, 1, 2)?.pad_with_zeros(2, 1, 1)?.reshape((c, (h + 3) * (w + 2)))?.t()?.contiguous()?)
}

pub fn rows_to_channels(rows: &Tensor, bias: &Tensor, h: usize, w: usize) -> Result<Tensor> {
    let c = rows.dim(1)?;
    #[cfg(target_os = "macos")]
    if runs_fused(rows) {
        return metal::image("rows_to_channels", &[rows, bias], (c, h, w), (c, h, w).into());
    }
    let biased = rows.broadcast_add(&bias.reshape((1, c))?)?;
    Ok(biased.reshape((h, w + 2, c))?.narrow(1, 0, w)?.permute((2, 0, 1))?.contiguous()?)
}

pub fn shuffle_add(cells: &Tensor, skip: &Tensor, (channels, height, width): (usize, usize, usize), gelu: bool) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(cells) {
        return metal::shuffle_add(cells, skip, (channels, height, width), gelu);
    }
    let shuffled = cells.reshape((channels, 2, 2, height, width))?.permute((0, 3, 1, 4, 2))?.reshape((1, channels, 2 * height, 2 * width))?;
    let sum = (shuffled + skip)?;
    Ok(if gelu { sum.gelu_erf()? } else { sum })
}

pub fn channel_norm_gelu(x: &Tensor, weight: &Tensor, bias: &Tensor, eps: f64) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(x) {
        return metal::channel_norm_gelu(x, weight, bias, eps);
    }
    let norm = candle_nn::LayerNorm::new(weight.flatten_all()?, bias.flatten_all()?, eps);
    Ok(crate::nn::ln_channels(x, &norm)?.gelu_erf()?)
}

pub fn split_rotary_heads(qkv: &Tensor, rope: &Rope, layout: HeadLayout) -> Result<(Tensor, Tensor, Tensor)> {
    #[cfg(target_os = "macos")]
    if runs_fused(qkv) {
        let part = |part: u32| metal::split_rotary_heads(qkv, &rope.packed, layout, part);
        return Ok((part(0)?, part(1)?, part(2)?));
    }
    let hidden = layout.hidden();
    let (across, window) = (layout.windows_across(), layout.window);
    let windowed = qkv
        .reshape((across, window, across, window, 3 * hidden))?
        .permute((0, 2, 1, 3, 4))?
        .reshape((layout.windows(), layout.length(), 3, layout.heads, layout.head_dim))?;
    let part = |i: usize| -> Result<Tensor> { Ok(windowed.narrow(2, i, 1)?.squeeze(2)?.transpose(1, 2)?.contiguous()?) };
    Ok((rotate(&part(0)?, rope)?, rotate(&part(1)?, rope)?, part(2)?))
}

fn rotate(x: &Tensor, rope: &Rope) -> Result<Tensor> {
    let dims = x.dims().to_vec();
    let mut paired = dims.clone();
    let last = paired.pop().unwrap_or(0);
    paired.extend([last / 2, 2]);
    let p = x.reshape(paired.as_slice())?;
    let a = p.narrow(candle_core::D::Minus1, 0, 1)?;
    let b = p.narrow(candle_core::D::Minus1, 1, 1)?;
    let rotated = Tensor::cat(&[b.neg()?, a], candle_core::D::Minus1)?.reshape(dims.as_slice())?;
    Ok((x.broadcast_mul(&rope.cos)? + rotated.broadcast_mul(&rope.sin)?)?)
}

pub fn windowed_attention(qkv: &Tensor, rope: &Rope, layout: HeadLayout, scale: f64) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if let Some(merged) = metal::windowed_attention(qkv, &rope.packed, layout, scale)? {
        return Ok(merged);
    }
    let (q, k, v) = split_rotary_heads(qkv, rope, layout)?;
    merge_window_heads(&crate::nn::sdpa(&q, &k, &v, None, scale)?, layout)
}

pub fn merge_window_heads(heads: &Tensor, layout: HeadLayout) -> Result<Tensor> {
    #[cfg(target_os = "macos")]
    if runs_fused(heads) {
        return metal::merge_window_heads(heads, layout);
    }
    let (across, window) = (layout.windows_across(), layout.window);
    Ok(heads
        .transpose(1, 2)?
        .reshape((across, across, window, window, layout.hidden()))?
        .permute((0, 2, 1, 3, 4))?
        .reshape((1, layout.side * layout.side, layout.hidden()))?)
}

#[cfg(target_os = "macos")]
mod metal {
    use candle_core::{DType, Device, Shape, Tensor};

    use super::{Epilogue, HeadLayout};
    use crate::Result;
    use crate::metal::{
        AttentionParams, BoxParams, ChannelNormParams, ColumnsParams, GemmParams, Grid, HeadParams, ImageParams, Launch, Params, PlaneParams, ShuffleParams, Source, narrow, supports,
    };

    const GEMM_ROWS: usize = 64;
    const GEMM_COLUMNS: usize = 128;
    const GEMM_THREADS: usize = 128;
    const GEMM_ALIGNMENT: usize = 16;
    const ATTENTION_QUERIES: usize = 64;
    const ATTENTION_THREADS: usize = 128;
    const ATTENTION_HEAD: usize = 64;

    fn elementwise(kernel: &'static str, params: Params, shape: Shape, dtype: DType, inputs: Vec<Tensor>) -> Result<Tensor> {
        let threads = shape.elem_count();
        Launch { kernel, source: Source::Elementwise, params, shape, dtype, grid: Grid::Threads(threads), inputs }.run()
    }

    fn alike(x: &Tensor, others: &[&Tensor]) -> Result<Vec<Tensor>> {
        let mut all = vec![x.contiguous()?];
        for t in others {
            all.push(t.to_dtype(x.dtype())?.contiguous()?);
        }
        Ok(all)
    }

    fn invalid(what: String) -> crate::Error {
        crate::Error::Model(what)
    }

    pub fn columns(kernel: &'static str, x: &Tensor, bias: &Tensor, residual: Option<&Tensor>) -> Result<Tensor> {
        let columns = bias.elem_count();
        if x.dims().last() != Some(&columns) || residual.is_some_and(|r| r.dims() != x.dims()) {
            return Err(invalid(format!("{kernel} with bias {:?} on {:?}", bias.dims(), x.dims())));
        }
        let count = x.elem_count();
        let params = Params::Columns(ColumnsParams { count: narrow(count)?, columns: narrow(columns)? });
        let others: Vec<&Tensor> = std::iter::once(bias).chain(residual).collect();
        elementwise(kernel, params, x.shape().clone(), x.dtype(), alike(x, &others)?)
    }

    pub fn planes(kernel: &'static str, x: &Tensor, per_channel: &[&Tensor], plane: usize) -> Result<Tensor> {
        let channels = per_channel.first().map_or(0, |b| b.elem_count());
        if plane == 0 || channels == 0 || !x.elem_count().is_multiple_of(plane * channels) || per_channel.iter().any(|t| t.elem_count() != channels) {
            return Err(invalid(format!("{kernel} of {:?} by {channels} channels of {plane}", x.dims())));
        }
        let params = Params::Planes(PlaneParams { count: narrow(x.elem_count())?, plane: narrow(plane)?, channels: narrow(channels)? });
        elementwise(kernel, params, x.shape().clone(), x.dtype(), alike(x, per_channel)?)
    }

    pub fn image(kernel: &'static str, inputs: &[&Tensor], (channels, height, width): (usize, usize, usize), shape: Shape) -> Result<Tensor> {
        let [x, rest @ ..] = inputs else { return Err(invalid(format!("{kernel} without inputs"))) };
        let params = Params::Image(ImageParams { channels: narrow(channels)?, height: narrow(height)?, width: narrow(width)? });
        elementwise(kernel, params, shape, x.dtype(), alike(x, rest)?)
    }

    pub fn shuffle_add(cells: &Tensor, skip: &Tensor, (channels, height, width): (usize, usize, usize), gelu: bool) -> Result<Tensor> {
        let shape = Shape::from((1, channels, 2 * height, 2 * width));
        if cells.elem_count() != 4 * channels * height * width || skip.dims() != shape.dims() {
            return Err(invalid(format!("shuffle {:?} onto {:?}", cells.dims(), skip.dims())));
        }
        let params = Params::Shuffle(ShuffleParams { channels: narrow(channels)?, height: narrow(height)?, width: narrow(width)?, gelu: u32::from(gelu) });
        elementwise("shuffle_add", params, shape, cells.dtype(), alike(cells, &[skip])?)
    }

    pub fn channel_norm_gelu(x: &Tensor, weight: &Tensor, bias: &Tensor, eps: f64) -> Result<Tensor> {
        let (images, channels, height, width) = x.dims4()?;
        if images != 1 || weight.elem_count() != channels || bias.elem_count() != channels {
            return Err(invalid(format!("channel norm of {:?} by {:?}", x.dims(), weight.dims())));
        }
        let pixels = height * width;
        let params = Params::ChannelNorm(ChannelNormParams { channels: narrow(channels)?, pixels: narrow(pixels)?, eps: eps as f32 });
        let launch = Launch { kernel: "channel_norm_gelu", source: Source::Elementwise, params, shape: x.shape().clone(), dtype: x.dtype(), grid: Grid::Threads(pixels), inputs: alike(x, &[weight, bias])? };
        launch.run()
    }

    fn head_params(layout: HeadLayout, part: u32) -> Result<HeadParams> {
        if layout.window == 0 || !layout.side.is_multiple_of(layout.window) || !layout.head_dim.is_multiple_of(2) {
            return Err(invalid(format!("windows of {} do not tile a grid of {}", layout.window, layout.side)));
        }
        Ok(HeadParams { side: narrow(layout.side)?, window: narrow(layout.window)?, heads: narrow(layout.heads)?, head_dim: narrow(layout.head_dim)?, part })
    }

    pub fn split_rotary_heads(qkv: &Tensor, rope: &Tensor, layout: HeadLayout, part: u32) -> Result<Tensor> {
        if qkv.elem_count() != layout.side * layout.side * 3 * layout.hidden() || rope.dims() != [2, layout.length(), layout.head_dim] {
            return Err(invalid(format!("split heads of {:?} with rope {:?}", qkv.dims(), rope.dims())));
        }
        let shape = Shape::from((layout.windows(), layout.heads, layout.length(), layout.head_dim));
        let launch = Launch {
            kernel: "split_rotary_heads",
            source: Source::Elementwise,
            params: Params::Heads(head_params(layout, part)?),
            grid: Grid::Threads(shape.elem_count() / 2),
            shape,
            dtype: qkv.dtype(),
            inputs: alike(qkv, &[rope])?,
        };
        launch.run()
    }

    pub fn merge_window_heads(heads: &Tensor, layout: HeadLayout) -> Result<Tensor> {
        if heads.dims() != [layout.windows(), layout.heads, layout.length(), layout.head_dim] {
            return Err(invalid(format!("merge heads of {:?}", heads.dims())));
        }
        let shape = Shape::from((1, layout.side * layout.side, layout.hidden()));
        elementwise("merge_window_heads", Params::Heads(head_params(layout, 0)?), shape, heads.dtype(), alike(heads, &[])?)
    }

    pub fn box_bias(rows: &Tensor, columns: &Tensor, dtype: DType, (queries, side, heads): (usize, usize, usize)) -> Result<Tensor> {
        if columns.dims() != [queries, side, heads] {
            return Err(invalid(format!("box bias rows {:?} columns {:?}", rows.dims(), columns.dims())));
        }
        let params = Params::Box(BoxParams { queries: narrow(queries)?, side: narrow(side)?, heads: narrow(heads)? });
        let full = |t: &Tensor| -> Result<Tensor> { Ok(t.to_dtype(DType::F32)?.contiguous()?) };
        elementwise("box_bias", params, Shape::from((1, heads, queries + 1, side * side)), dtype, vec![full(rows)?, full(columns)?])
    }

    fn starts_aligned(t: &Tensor) -> bool {
        (t.layout().start_offset() * t.dtype().size_in_bytes()).is_multiple_of(GEMM_ALIGNMENT)
    }

    fn extent(v: usize) -> Option<i32> {
        i32::try_from(v).ok()
    }

    fn tensor_ops(t: &Tensor) -> bool {
        compiled(t, Source::TensorOps)
    }

    fn compiled(t: &Tensor, source: Source) -> bool {
        matches!(t.device(), Device::Metal(device) if supports(device, source))
    }

    pub fn windowed_attention(qkv: &Tensor, rope: &Tensor, layout: HeadLayout, scale: f64) -> Result<Option<Tensor>> {
        let tokens = layout.side * layout.side;
        let fits = qkv.dtype() == DType::F16
            && rope.dtype() == DType::F16
            && layout.head_dim == ATTENTION_HEAD
            && layout.window > 0
            && layout.side.is_multiple_of(layout.window)
            && layout.length().is_multiple_of(ATTENTION_QUERIES)
            && qkv.elem_count() == tokens * 3 * layout.hidden()
            && rope.dims() == [2, layout.length(), layout.head_dim]
            && starts_aligned(qkv)
            && starts_aligned(rope);
        if !fits || !compiled(qkv, Source::Attention) {
            return Ok(None);
        }
        let params = AttentionParams { side: narrow(layout.side)?, window: narrow(layout.window)?, heads: narrow(layout.heads)?, scale: scale as f32 };
        let launch = Launch {
            kernel: "window_attention_f16",
            source: Source::Attention,
            params: Params::Attention(params),
            shape: Shape::from((1, tokens, layout.hidden())),
            dtype: DType::F16,
            grid: Grid::Groups { across: layout.length() / ATTENTION_QUERIES, down: layout.heads * layout.windows(), threads: ATTENTION_THREADS },
            inputs: vec![qkv.contiguous()?, rope.contiguous()?],
        };
        Ok(Some(launch.run()?))
    }

    fn gemm(kernel: &'static str, (rows, columns, inner): (usize, usize, usize), epilogue: i32, inputs: Vec<Tensor>) -> Result<Option<Tensor>> {
        let (Some(m), Some(n), Some(k)) = (extent(rows), extent(columns), extent(inner)) else { return Ok(None) };
        let launch = Launch {
            kernel,
            source: Source::TensorOps,
            params: Params::Gemm(GemmParams { rows: m, columns: n, inner: k, epilogue }),
            shape: Shape::from((rows, columns)),
            dtype: DType::F16,
            grid: Grid::Groups { across: columns.div_ceil(GEMM_COLUMNS), down: rows.div_ceil(GEMM_ROWS), threads: GEMM_THREADS },
            inputs,
        };
        Ok(Some(launch.run()?))
    }

    pub fn channels(weight: &Tensor, x: &Tensor, bias: &Tensor) -> Result<Option<Tensor>> {
        let ((rows, inner), (x_inner, columns)) = (weight.dims2()?, x.dims2()?);
        let fits = [weight, x, bias].iter().all(|t| t.dtype() == DType::F16 && t.is_contiguous())
            && inner == x_inner
            && bias.elem_count() == rows
            && columns.is_multiple_of(8)
            && starts_aligned(weight)
            && starts_aligned(x);
        if !fits || !tensor_ops(x) {
            return Ok(None);
        }
        gemm("channels_f16", (rows, columns, inner), 0, vec![weight.clone(), x.clone(), bias.clone()])
    }

    pub fn linear(x: &Tensor, weight: &Tensor, bias: &Tensor, epilogue: Epilogue, shape: &[usize]) -> Result<Option<Tensor>> {
        let ((rows, inner), (columns, weight_inner)) = (x.dims2()?, weight.dims2()?);
        let half = [x, weight, bias].iter().all(|t| t.dtype() == DType::F16);
        let residual = match epilogue {
            Epilogue::Residual(r) => Some(r),
            _ => None,
        };
        let fits = half
            && inner == weight_inner
            && bias.elem_count() == columns
            && weight.is_contiguous()
            && inner.is_multiple_of(8)
            && starts_aligned(x)
            && starts_aligned(weight)
            && residual.is_none_or(|r| r.dtype() == DType::F16 && r.dims() == shape);
        if !fits || !tensor_ops(x) {
            return Ok(None);
        }
        let code = match epilogue {
            Epilogue::Bias => 0,
            Epilogue::Gelu => 1,
            Epilogue::Relu => 2,
            Epilogue::Residual(_) => 3,
        };
        let bias = bias.contiguous()?;
        let residual = match residual {
            Some(r) => r.contiguous()?,
            None => bias.clone(),
        };
        gemm("linear_f16", (rows, columns, inner), code, vec![x.clone(), weight.clone(), bias, residual])
    }
}

#[cfg(test)]
mod tests {
    use candle_core::{D, Device};

    use super::*;

    fn random(shape: &[usize], device: &Device, dtype: DType) -> Tensor {
        Tensor::randn(0f32, 1f32, shape, device).unwrap().to_dtype(dtype).unwrap()
    }

    fn max_diff(a: &Tensor, b: &Tensor) -> f32 {
        (a.to_dtype(DType::F32).unwrap() - b.to_dtype(DType::F32).unwrap()).unwrap().abs().unwrap().flatten_all().unwrap().max(D::Minus1).unwrap().to_scalar::<f32>().unwrap()
    }

    fn on_cpu(t: &Tensor) -> Tensor {
        t.to_device(&Device::Cpu).unwrap().to_dtype(DType::F32).unwrap()
    }

    fn rope_on(cpu: &Rope, device: &Device, dtype: DType) -> Rope {
        Rope::new(cpu.cos.to_device(device).unwrap().to_dtype(dtype).unwrap(), cpu.sin.to_device(device).unwrap().to_dtype(dtype).unwrap()).unwrap()
    }

    fn parity(dtype: DType, tolerance: f32) {
        let Ok(gpu) = Device::new_metal(0) else { return };
        let cpu = Device::Cpu;
        for layout in [
            HeadLayout { side: 12, window: 4, heads: 3, head_dim: 8 },
            HeadLayout { side: 6, window: 6, heads: 2, head_dim: 16 },
            HeadLayout { side: 72, window: 24, heads: 16, head_dim: 64 },
            HeadLayout { side: 72, window: 72, heads: 16, head_dim: 64 },
        ] {
            let hidden = layout.hidden();
            let tokens = layout.side * layout.side;
            let qkv = random(&[1, tokens, 3 * hidden], &gpu, dtype);
            let length = layout.length();
            let angles = Tensor::arange(0u32, (length * layout.head_dim) as u32, &cpu).unwrap().to_dtype(DType::F32).unwrap().affine(0.37, 0.0).unwrap().reshape((length, layout.head_dim)).unwrap();
            let rope = Rope::new(angles.cos().unwrap(), angles.sin().unwrap()).unwrap();
            let fused = split_rotary_heads(&qkv, &rope_on(&rope, &gpu, dtype), layout).unwrap();
            let reference = split_rotary_heads(&on_cpu(&qkv), &rope, layout).unwrap();
            for (f, r) in [(&fused.0, &reference.0), (&fused.1, &reference.1), (&fused.2, &reference.2)] {
                assert_eq!(f.dims(), r.dims());
                assert!(max_diff(&on_cpu(f), r) < tolerance, "split {dtype:?}: {}", max_diff(&on_cpu(f), r));
            }
            let merged = merge_window_heads(&fused.0, layout).unwrap();
            let reference = merge_window_heads(&on_cpu(&fused.0), layout).unwrap();
            assert_eq!(merged.dims(), reference.dims());
            assert_eq!(max_diff(&on_cpu(&merged), &reference), 0.0);
            let unrotated = merge_window_heads(&fused.2, layout).unwrap();
            let v = on_cpu(&qkv).narrow(2, 2 * hidden, hidden).unwrap();
            assert_eq!(max_diff(&on_cpu(&unrotated), &v), 0.0, "round trip {dtype:?}");
        }
        let x = random(&[2, 37, 19], &gpu, dtype);
        let bias = random(&[19], &gpu, dtype);
        let residual = random(&[2, 37, 19], &gpu, dtype);
        let (xc, bc, rc) = (on_cpu(&x), on_cpu(&bias), on_cpu(&residual));
        assert!(max_diff(&on_cpu(&add_bias(&x, &bias).unwrap()), &add_bias(&xc, &bc).unwrap()) < tolerance);
        assert!(max_diff(&on_cpu(&add_bias_gelu(&x, &bias).unwrap()), &add_bias_gelu(&xc, &bc).unwrap()) < tolerance);
        assert!(max_diff(&on_cpu(&add_bias_relu(&x, &bias).unwrap()), &add_bias_relu(&xc, &bc).unwrap()) < tolerance);
        assert!(max_diff(&on_cpu(&add_bias_residual(&x, &bias, &residual).unwrap()), &add_bias_residual(&xc, &bc, &rc).unwrap()) < tolerance);
        let image = random(&[6, 5, 7], &gpu, dtype);
        let per_channel = random(&[6, 1, 1], &gpu, dtype);
        let shift = random(&[6, 1, 1], &gpu, dtype);
        let (ic, pc, sc) = (on_cpu(&image), on_cpu(&per_channel), on_cpu(&shift));
        assert!(max_diff(&on_cpu(&channel_bias(&image, &per_channel, 35).unwrap()), &channel_bias(&ic, &pc, 35).unwrap()) < tolerance);
        assert!(max_diff(&on_cpu(&channel_affine_relu(&image, &per_channel, &shift, 35).unwrap()), &channel_affine_relu(&ic, &pc, &sc, 35).unwrap()) < tolerance);
        let rows = padded_rows(&image).unwrap();
        assert_eq!(max_diff(&on_cpu(&rows), &padded_rows(&ic).unwrap()), 0.0);
        let convolved = rows.narrow(0, 0, 5 * 9).unwrap();
        let channel_shift = random(&[6], &gpu, dtype);
        let back = rows_to_channels(&convolved, &channel_shift, 5, 7).unwrap();
        assert!(max_diff(&on_cpu(&back), &rows_to_channels(&on_cpu(&convolved), &on_cpu(&channel_shift), 5, 7).unwrap()) < tolerance);
        let cells = random(&[4 * 6, 5 * 7], &gpu, dtype);
        let skip = random(&[1, 6, 10, 14], &gpu, dtype);
        for gelu in [false, true] {
            let fused = shuffle_add(&cells, &skip, (6, 5, 7), gelu).unwrap();
            assert!(max_diff(&on_cpu(&fused), &shuffle_add(&on_cpu(&cells), &on_cpu(&skip), (6, 5, 7), gelu).unwrap()) < tolerance, "shuffle {dtype:?} gelu {gelu}");
        }
        let normed = channel_norm_gelu(&skip, &per_channel, &shift, 1e-6).unwrap();
        assert!(max_diff(&on_cpu(&normed), &channel_norm_gelu(&on_cpu(&skip), &pc, &sc, 1e-6).unwrap()) < tolerance, "channel norm {dtype:?}");
        let rows = random(&[5, 7, 3], &gpu, DType::F32);
        let columns = random(&[5, 7, 3], &gpu, DType::F32);
        let fused = box_bias(&rows, &columns, dtype).unwrap();
        let reference = box_bias(&on_cpu(&rows), &on_cpu(&columns), DType::F32).unwrap();
        assert_eq!(fused.dims(), &[1, 3, 6, 49]);
        assert!(max_diff(&on_cpu(&fused), &reference) < tolerance, "box bias {dtype:?}");
    }

    #[test]
    fn fused_kernels_match_the_composed_ops_in_full_precision() {
        parity(DType::F32, 1e-5);
    }

    #[test]
    fn fused_kernels_match_the_composed_ops_in_half_precision() {
        parity(DType::F16, 2e-2);
    }

    fn linear_parity(device: &Device, dtype: DType, tolerance: f32) {
        for (rows, inner, columns) in [(5, 7, 3), (201, 256, 256), (130, 64, 70), (517, 1024, 3072)] {
            let scale = 1.0 / (inner as f64).sqrt();
            let x = random(&[1, rows, inner], device, dtype);
            let w = (random(&[columns, inner], device, DType::F32) * scale).unwrap().to_dtype(dtype).unwrap();
            let b = random(&[columns], device, dtype);
            let residual = random(&[1, rows, columns], device, dtype);
            let (xc, wc, bc, rc) = (on_cpu(&x), on_cpu(&w), on_cpu(&b), on_cpu(&residual));
            let reference = xc.broadcast_matmul(&wc.t().unwrap()).unwrap().broadcast_add(&bc).unwrap();
            let cases = [
                (Epilogue::Bias, Epilogue::Bias, reference.clone()),
                (Epilogue::Gelu, Epilogue::Gelu, reference.gelu_erf().unwrap()),
                (Epilogue::Relu, Epilogue::Relu, reference.relu().unwrap()),
                (Epilogue::Residual(&residual), Epilogue::Residual(&rc), (&reference + &rc).unwrap()),
            ];
            for (on_device, on_host, expected) in cases {
                let got = linear(&x, &w, &b, on_device).unwrap();
                assert_eq!(got.dims(), &[1, rows, columns]);
                let diff = max_diff(&on_cpu(&got), &expected);
                assert!(diff < tolerance, "{rows}×{inner}×{columns} {dtype:?} on {device:?}: {diff}");
                assert!(max_diff(&linear(&xc, &wc, &bc, on_host).unwrap(), &expected) < 1e-4);
            }
        }
    }

    #[test]
    fn windowed_attention_matches_split_heads_through_candle_attention() {
        let Ok(gpu) = Device::new_metal(0) else { return };
        for layout in [HeadLayout { side: 72, window: 24, heads: 16, head_dim: 64 }, HeadLayout { side: 72, window: 72, heads: 16, head_dim: 64 }, HeadLayout { side: 16, window: 8, heads: 3, head_dim: 64 }] {
            let tokens = layout.side * layout.side;
            let qkv = random(&[1, tokens, 3 * layout.hidden()], &gpu, DType::F16);
            let length = layout.length();
            let angles = Tensor::arange(0u32, (length * layout.head_dim) as u32, &Device::Cpu).unwrap().to_dtype(DType::F32).unwrap().affine(0.37, 0.0).unwrap().reshape((length, layout.head_dim)).unwrap();
            let rope = rope_on(&Rope::new(angles.cos().unwrap(), angles.sin().unwrap()).unwrap(), &gpu, DType::F16);
            let fused = windowed_attention(&qkv, &rope, layout, 0.125).unwrap();
            let (q, k, v) = split_rotary_heads(&qkv, &rope, layout).unwrap();
            let reference = merge_window_heads(&crate::nn::sdpa(&q.to_dtype(DType::F32).unwrap(), &k.to_dtype(DType::F32).unwrap(), &v.to_dtype(DType::F32).unwrap(), None, 0.125).unwrap(), layout).unwrap();
            assert_eq!(fused.dims(), reference.dims());
            let diff = max_diff(&on_cpu(&fused), &on_cpu(&reference));
            assert!(diff < 5e-3, "{layout:?}: {diff}");
        }
    }

    #[test]
    fn channel_products_match_a_matrix_product_with_a_row_bias() {
        let Ok(gpu) = Device::new_metal(0) else { return };
        for (rows, inner, columns) in [(4, 3, 10), (256, 256, 5184), (130, 72, 96)] {
            let w = (random(&[rows, inner], &gpu, DType::F32) / (inner as f64).sqrt()).unwrap().to_dtype(DType::F16).unwrap();
            let x = random(&[inner, columns], &gpu, DType::F16);
            let b = random(&[rows], &gpu, DType::F16);
            let expected = on_cpu(&w).matmul(&on_cpu(&x)).unwrap().broadcast_add(&on_cpu(&b).reshape((rows, 1)).unwrap()).unwrap();
            let diff = max_diff(&on_cpu(&channels(&w, &x, &b).unwrap()), &expected);
            assert!(diff < 2e-2, "{rows}×{inner}×{columns}: {diff}");
        }
    }

    #[test]
    fn linear_layers_match_a_matrix_product_with_their_epilogue() {
        linear_parity(&Device::Cpu, DType::F32, 1e-4);
        if let Ok(gpu) = Device::new_metal(0) {
            linear_parity(&gpu, DType::F32, 1e-3);
            linear_parity(&gpu, DType::F16, 2e-2);
        }
    }
}
