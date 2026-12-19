use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use block2::StackBlock;
use filmlab_engine::darkroom::DepthMap;
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::NSString;
use rayon::prelude::*;

use super::{DepthProvider, f16_to_f32, f32_to_f16};

#[link(name = "CoreML", kind = "framework")]
unsafe extern "C" {}

const ML_COMPUTE_UNITS_CPU_AND_GPU: isize = 1;
const ML_COMPUTE_UNITS_CPU_AND_NEURAL_ENGINE: isize = 3;
const ML_MULTI_ARRAY_FLOAT16: isize = 65552;
const ML_MULTI_ARRAY_FLOAT32: isize = 65568;
const Z_MIN_M: f32 = 0.1;
const Z_CAP_M: f32 = 3000.0;
const FAST_MODEL: &str = "depth_anything_v2_small.mlmodelc";
const FAST_LANDSCAPE: (usize, usize, &str) = (518, 392, "landscape_518x392");
const FAST_PORTRAIT: (usize, usize, &str) = (392, 518, "portrait_392x518");
const FAST_NEAR_M: f32 = 1.2;
const FAST_FAR_M: f32 = 60.0;
const FAST_LOW_PERCENTILE: f32 = 0.02;
const FAST_HIGH_PERCENTILE: f32 = 0.98;
const FAST_SKY_FRACTION: f32 = 0.02;
const DEPTH_PRO: Placement = Placement { units: ML_COMPUTE_UNITS_CPU_AND_GPU, stays_loaded: false };
const FAST: Placement = Placement { units: ML_COMPUTE_UNITS_CPU_AND_NEURAL_ENGINE, stays_loaded: true };

/// Where Core ML runs a model, and whether it stays loaded between predictions.
#[derive(Clone, Copy)]
struct Placement {
    units: isize,
    stays_loaded: bool,
}

static COREML_LOCK: Mutex<()> = Mutex::new(());

fn models_dir() -> PathBuf {
    std::env::var_os("FILMLAB_MODELS_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/Filmlab/Models")))
        .unwrap_or_else(|| PathBuf::from("/Library/Application Support/Filmlab/Models"))
}

pub struct CoreMlDepthProvider {
    models_dir: PathBuf,
}

/// Depth Anything V2 Small on the Neural Engine: relative depth in tens of milliseconds, without the GPU, shown while
/// Depth Pro measures the metric depth that replaces it.
pub struct FastDepthProvider {
    model: PathBuf,
}

impl FastDepthProvider {
    pub fn default_location() -> FastDepthProvider {
        FastDepthProvider { model: models_dir().join(FAST_MODEL) }
    }
}

impl DepthProvider for FastDepthProvider {
    fn available(&self) -> bool {
        self.model.join("coremldata.bin").exists()
    }

    fn estimate(&self, rgba: &[u8], w: usize, h: usize, focal_35mm: Option<f32>) -> Result<DepthMap, String> {
        let (tw, th, function) = if h > w { FAST_PORTRAIT } else { FAST_LANDSCAPE };
        let input = resize_nchw_f16(rgba, w, h, tw, th);
        let (relative, shape) = predict_tensor_on(&self.model, Some(function), &input, [1, 3, th as isize, tw as isize], "inverse_depth", FAST)?;
        if relative.len() != tw * th {
            return Err(format!("unexpected fast inverse_depth shape {shape:?}"));
        }
        let (dw, dh) = if w >= h { (tw, (tw * h / w.max(1)).max(2)) } else { ((th * w / h.max(1)).max(2), th) };
        let resampled = resample(&relative, (tw, th), (dw, dh));
        let long_edge = dw.max(dh) as f32;
        let f_px = focal_35mm.filter(|&mm| mm > 4.0 && mm < 2000.0).map_or(long_edge * 0.85, |mm| long_edge * mm / 36.0);
        Ok(DepthMap::new(dw, dh, metres_from_relative(&resampled), f_px).with_relative_scale())
    }
}

fn resample(src: &[f32], (sw, sh): (usize, usize), (dw, dh): (usize, usize)) -> Vec<f32> {
    let columns = taps(0, dw, sw as f32 / dw as f32, sw);
    let rows = taps(0, dh, sh as f32 / dh as f32, sh);
    let mut out = Vec::with_capacity(dw * dh);
    for row in &rows {
        let (top, bottom) = (&src[row.near * sw..(row.near + 1) * sw], &src[row.far * sw..(row.far + 1) * sw]);
        for col in &columns {
            let lo = top[col.near] + (top[col.far] - top[col.near]) * col.weight;
            let hi = bottom[col.near] + (bottom[col.far] - bottom[col.near]) * col.weight;
            out.push(lo + (hi - lo) * row.weight);
        }
    }
    out
}

fn percentile(values: &mut [f32], at: f32) -> f32 {
    let index = ((values.len() - 1) as f32 * at).round() as usize;
    *values.select_nth_unstable_by(index, f32::total_cmp).1
}

/// Metres from relative inverse depth, linear in inverse depth as the model's output is: what the model sees as
/// infinitely far (sky) sits at the cap Depth Pro uses, and of the rest the nearest few percent at `FAST_NEAR_M` and
/// the farthest at `FAST_FAR_M`.
fn metres_from_relative(relative: &[f32]) -> Vec<f32> {
    let nearest = relative.iter().copied().filter(|v| v.is_finite()).fold(0.0f32, f32::max);
    let sky = nearest * FAST_SKY_FRACTION;
    let mut ground: Vec<f32> = relative.iter().copied().filter(|&v| v.is_finite() && v > sky).collect();
    if ground.is_empty() {
        return vec![Z_CAP_M; relative.len()];
    }
    let (low, high) = (percentile(&mut ground, FAST_LOW_PERCENTILE), percentile(&mut ground, FAST_HIGH_PERCENTILE));
    let span = (high - low).max(f32::EPSILON);
    let (near_inv, far_inv) = (FAST_NEAR_M.recip(), FAST_FAR_M.recip());
    relative
        .iter()
        .map(|&v| {
            if !v.is_finite() || v <= sky {
                return Z_CAP_M;
            }
            let inverse = far_inv + (v - low) / span * (near_inv - far_inv);
            if inverse <= Z_CAP_M.recip() { Z_CAP_M } else { inverse.recip().clamp(Z_MIN_M, Z_CAP_M) }
        })
        .collect()
}

impl CoreMlDepthProvider {
    pub fn default_location() -> CoreMlDepthProvider {
        CoreMlDepthProvider { models_dir: models_dir() }
    }

    fn depth_model_path(&self) -> PathBuf {
        self.models_dir.join("depthpro2-h_w1.mlmodelc")
    }

    fn fov_model_path(&self, portrait: bool) -> PathBuf {
        let name = if portrait { "depthpro2-fov_768x512.mlmodelc" } else { "depthpro2-fov_512x768.mlmodelc" };
        self.models_dir.join(name)
    }

    fn estimate_fov_f_px(&self, rgba: &[u8], sw: usize, sh: usize, full_w: usize, full_h: usize, portrait: bool) -> Option<f32> {
        let path = self.fov_model_path(portrait);
        if !path.exists() {
            return None;
        }
        let (tw, th) = if portrait { (512usize, 768usize) } else { (768usize, 512usize) };
        let input = resize_nchw_f16(rgba, sw, sh, tw, th);
        let (fov, _) = predict_tensor(&path, None, &input, [1, 3, th as isize, tw as isize], "fov").ok()?;
        if fov.len() < 2 || !fov[0].is_finite() || !fov[1].is_finite() {
            return None;
        }
        let f_px = if portrait {
            let half = (fov[0].clamp(5.0, 165.0) * 0.5).to_radians();
            0.5 * (full_w as f32) / half.tan()
        } else {
            let half = (fov[1].clamp(5.0, 165.0) * 0.5).to_radians();
            0.5 * (full_h as f32) / half.tan()
        };
        (f_px.is_finite() && f_px > 10.0).then_some(f_px)
    }
}

impl DepthProvider for CoreMlDepthProvider {
    fn available(&self) -> bool {
        self.depth_model_path().exists()
    }

    fn estimate(&self, rgba: &[u8], w: usize, h: usize, focal_35mm: Option<f32>) -> Result<DepthMap, String> {
        let model_path = self.depth_model_path();
        if !model_path.exists() {
            return Err(format!("Core ML depth model not found at {}", model_path.display()));
        }
        let portrait = h > w;
        let (tw, th, func) = if portrait { (1024usize, 1536usize, "res_1024x1536") } else { (1536usize, 1024usize, "res_1536x1024") };
        let (input_f16, full_w, full_h, ox, oy) = cover_crop_nchw_f16(rgba, w, h, tw, th);

        let _guard = COREML_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (inv_depth, out_shape) = predict_tensor(&model_path, Some(func), &input_f16, [1, 3, th as isize, tw as isize], "inverse_depth")?;
        if inv_depth.len() != tw * th {
            return Err(format!("unexpected inverse_depth shape {out_shape:?}"));
        }

        let long_edge = full_w.max(full_h) as f32;
        let f_px = focal_35mm
            .filter(|&mm| mm > 4.0 && mm < 2000.0)
            .map(|mm| long_edge * mm / 36.0)
            .or_else(|| self.estimate_fov_f_px(rgba, w, h, full_w, full_h, portrait))
            .unwrap_or(long_edge * 0.85);

        let scale = f_px / (tw as f32);
        let mut metres = vec![Z_CAP_M; full_w * full_h];
        for j in 0..full_h {
            let cy = j.saturating_sub(oy).min(th - 1);
            for i in 0..full_w {
                let cx = i.saturating_sub(ox).min(tw - 1);
                let inv = inv_depth[cy * tw + cx];
                metres[j * full_w + i] = if !inv.is_finite() || inv <= 1e-6 {
                    Z_CAP_M
                } else {
                    (scale / inv).clamp(Z_MIN_M, Z_CAP_M)
                };
            }
        }
        Ok(DepthMap::new(full_w, full_h, metres, f_px))
    }
}

fn cover_crop_nchw_f16(rgba: &[u8], sw: usize, sh: usize, tw: usize, th: usize) -> (Vec<u16>, usize, usize, usize, usize) {
    let scale = (tw as f64 / sw.max(1) as f64).max(th as f64 / sh.max(1) as f64);
    let full_w = ((sw as f64 * scale).round() as usize).max(tw);
    let full_h = ((sh as f64 * scale).round() as usize).max(th);
    let ox = (full_w - tw) / 2;
    let oy = (full_h - th) / 2;
    let out = sample_nchw_f16(rgba, (sw, sh), (full_w, full_h), (ox, oy), (tw, th));
    (out, full_w, full_h, ox, oy)
}

fn resize_nchw_f16(rgba: &[u8], sw: usize, sh: usize, tw: usize, th: usize) -> Vec<u16> {
    sample_nchw_f16(rgba, (sw, sh), (tw, th), (0, 0), (tw, th))
}

#[derive(Clone, Copy)]
struct Tap {
    near: usize,
    far: usize,
    weight: f32,
}

fn taps(offset: usize, len: usize, step: f32, src_len: usize) -> Vec<Tap> {
    let max = src_len.saturating_sub(1) as f32;
    (0..len)
        .map(|i| {
            let f = (((offset + i) as f32 + 0.5) * step - 0.5).clamp(0.0, max);
            let near = f.floor() as usize;
            Tap { near, far: (near + 1).min(src_len.saturating_sub(1)), weight: f - near as f32 }
        })
        .collect()
}

fn sample_nchw_f16(rgba: &[u8], (sw, sh): (usize, usize), (full_w, full_h): (usize, usize), (ox, oy): (usize, usize), (tw, th): (usize, usize)) -> Vec<u16> {
    let plane = tw * th;
    let mut out = vec![0u16; 3 * plane];
    if plane == 0 || sw == 0 || sh == 0 || rgba.len() < sw * sh * 4 {
        return out;
    }
    let columns = taps(ox, tw, sw as f32 / full_w as f32, sw);
    let rows = taps(oy, th, sh as f32 / full_h as f32, sh);
    let inv255 = 1.0f32 / 255.0;
    let (red, rest) = out.split_at_mut(plane);
    let (green, blue) = rest.split_at_mut(plane);
    red.par_chunks_mut(tw)
        .zip(green.par_chunks_mut(tw))
        .zip(blue.par_chunks_mut(tw))
        .zip(rows.par_iter())
        .for_each(|(((r, g), b), row)| {
            let top = &rgba[row.near * sw * 4..(row.near + 1) * sw * 4];
            let bottom = &rgba[row.far * sw * 4..(row.far + 1) * sw * 4];
            for (i, col) in columns.iter().enumerate() {
                let (a, c) = (col.near * 4, col.far * 4);
                for (channel, dst) in [&mut r[i], &mut g[i], &mut b[i]].into_iter().enumerate() {
                    let p00 = f32::from(top[a + channel]);
                    let p10 = f32::from(top[c + channel]);
                    let p01 = f32::from(bottom[a + channel]);
                    let p11 = f32::from(bottom[c + channel]);
                    let lo = p00 + (p10 - p00) * col.weight;
                    let hi = p01 + (p11 - p01) * col.weight;
                    *dst = f32_to_f16((lo + (hi - lo) * row.weight) * inv255);
                }
            }
        });
    out
}

unsafe fn ns_error_text(err: *mut AnyObject) -> String {
    if err.is_null() {
        return "Core ML error".into();
    }
    let desc: Option<Retained<NSString>> = unsafe { msg_send![err, localizedDescription] };
    desc.map(|s| s.to_string()).unwrap_or_else(|| "Core ML error".into())
}

unsafe fn ns_number_array(vals: &[isize]) -> Retained<AnyObject> {
    let mut nums: Vec<Retained<AnyObject>> = Vec::with_capacity(vals.len());
    for &v in vals {
        let n: Retained<AnyObject> = unsafe { msg_send![class!(NSNumber), numberWithInteger: v] };
        nums.push(n);
    }
    let ptrs: Vec<*const AnyObject> = nums.iter().map(Retained::as_ptr).collect();
    unsafe { msg_send![class!(NSArray), arrayWithObjects: ptrs.as_ptr(), count: ptrs.len()] }
}

unsafe fn read_isize_array(arr: &AnyObject) -> Vec<usize> {
    let count: usize = unsafe { msg_send![arr, count] };
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let obj: *const AnyObject = unsafe { msg_send![arr, objectAtIndex: i] };
        let v: isize = unsafe { msg_send![obj, integerValue] };
        out.push(v.max(0) as usize);
    }
    out
}

// why: Depth Pro 2 H+ holds ~4.9 GiB on the GPU while MLModel lives and hangs on the Neural Engine; only the depth
// worker keeps it loaded between photos, the worker exits after its idle time, and computeUnits is pinned to CPUAndGPU
pub(crate) fn predict_tensor(
    modelc_path: &Path,
    function_name: Option<&str>,
    input_f16: &[u16],
    shape: [isize; 4],
    output_name: &str,
) -> Result<(Vec<f32>, Vec<usize>), String> {
    predict_tensor_on(modelc_path, function_name, input_f16, shape, output_name, DEPTH_PRO)
}

fn predict_tensor_on(
    modelc_path: &Path,
    function_name: Option<&str>,
    input_f16: &[u16],
    shape: [isize; 4],
    output_name: &str,
    placement: Placement,
) -> Result<(Vec<f32>, Vec<usize>), String> {
    autoreleasepool(|_| unsafe {
        let model = model_for(modelc_path, function_name, placement)?;
        let mut err: *mut AnyObject;

        let ns_shape = ns_number_array(&shape);
        let alloc: Allocated<AnyObject> = msg_send![class!(MLMultiArray), alloc];
        err = std::ptr::null_mut();
        let arr: Option<Retained<AnyObject>> = msg_send![
            alloc,
            initWithShape: &*ns_shape,
            dataType: ML_MULTI_ARRAY_FLOAT16,
            error: &mut err
        ];
        let arr = arr.ok_or_else(|| ns_error_text(err))?;

        let (c_dim, h_dim, w_dim) = (shape[1] as usize, shape[2] as usize, shape[3] as usize);
        let write_block = StackBlock::new(|ptr: *mut c_void, size: isize, strides_obj: *const AnyObject| {
            if ptr.is_null() || size < 0 || strides_obj.is_null() {
                return;
            }
            let strides = read_isize_array(&*strides_obj);
            if strides.len() != 4 {
                return;
            }
            let dst = std::slice::from_raw_parts_mut(ptr.cast::<u16>(), (size as usize) / 2);
            let contiguous = strides[3] == 1 && strides[2] == w_dim && strides[1] == h_dim * w_dim;
            if contiguous && dst.len() >= input_f16.len() {
                dst[..input_f16.len()].copy_from_slice(input_f16);
                return;
            }
            let plane = h_dim * w_dim;
            for c in 0..c_dim {
                for y in 0..h_dim {
                    for x in 0..w_dim {
                        let di = c * strides[1] + y * strides[2] + x * strides[3];
                        if di < dst.len() {
                            dst[di] = input_f16[c * plane + y * w_dim + x];
                        }
                    }
                }
            }
        });
        let _: () = msg_send![&*arr, getMutableBytesWithHandler: &*write_block];

        let feat_val: Option<Retained<AnyObject>> = msg_send![class!(MLFeatureValue), featureValueWithMultiArray: &*arr];
        let feat_val = feat_val.ok_or("failed to wrap input MLMultiArray")?;
        let key_ns = NSString::from_str("frame");
        let dict: Retained<AnyObject> = msg_send![class!(NSDictionary), dictionaryWithObject: &*feat_val, forKey: &*key_ns];
        let prov_alloc: Allocated<AnyObject> = msg_send![class!(MLDictionaryFeatureProvider), alloc];
        err = std::ptr::null_mut();
        let provider: Option<Retained<AnyObject>> = msg_send![prov_alloc, initWithDictionary: &*dict, error: &mut err];
        let provider = provider.ok_or_else(|| ns_error_text(err))?;

        err = std::ptr::null_mut();
        let out_provider: Option<Retained<AnyObject>> = msg_send![&*model, predictionFromFeatures: &*provider, error: &mut err];
        let out_provider = out_provider.ok_or_else(|| ns_error_text(err))?;

        let out_key = NSString::from_str(output_name);
        let out_val: Option<Retained<AnyObject>> = msg_send![&*out_provider, featureValueForName: &*out_key];
        let out_val = out_val.ok_or_else(|| format!("missing output feature {output_name}"))?;
        let out_arr: Option<Retained<AnyObject>> = msg_send![&*out_val, multiArrayValue];
        let out_arr = out_arr.ok_or_else(|| format!("output {output_name} is not an MLMultiArray"))?;

        let out_dtype: isize = msg_send![&*out_arr, dataType];
        let out_shape_obj: Retained<AnyObject> = msg_send![&*out_arr, shape];
        let out_strides_obj: Retained<AnyObject> = msg_send![&*out_arr, strides];
        let out_shape = read_isize_array(&out_shape_obj);
        let out_strides = read_isize_array(&out_strides_obj);
        let total: usize = out_shape.iter().copied().product();

        let mut result = vec![0.0f32; total];
        let result_ptr = result.as_mut_ptr();
        let read_block = StackBlock::new(|ptr: *const c_void, size: isize| {
            if ptr.is_null() || size <= 0 || out_shape.len() != out_strides.len() {
                return;
            }
            let out_slice = std::slice::from_raw_parts_mut(result_ptr, total);
            let packed = is_packed(&out_shape, &out_strides);
            match out_dtype {
                ML_MULTI_ARRAY_FLOAT16 => {
                    let elems = std::slice::from_raw_parts(ptr.cast::<u16>(), (size as usize) / 2);
                    gather(out_slice, elems, &out_shape, &out_strides, packed, f16_to_f32);
                }
                ML_MULTI_ARRAY_FLOAT32 => {
                    let elems = std::slice::from_raw_parts(ptr.cast::<f32>(), (size as usize) / 4);
                    gather(out_slice, elems, &out_shape, &out_strides, packed, |v| v);
                }
                _ => {}
            }
        });
        let _: () = msg_send![&*out_arr, getBytesWithHandler: &*read_block];
        Ok((result, out_shape))
    })
}

fn is_packed(shape: &[usize], strides: &[usize]) -> bool {
    let mut expect = 1usize;
    for (dim, stride) in shape.iter().zip(strides).rev() {
        if *dim > 1 && *stride != expect {
            return false;
        }
        expect *= dim;
    }
    true
}

fn gather<T: Copy>(dst: &mut [f32], src: &[T], shape: &[usize], strides: &[usize], packed: bool, convert: impl Fn(T) -> f32) {
    if packed {
        let covered = dst.len().min(src.len());
        for (d, &v) in dst[..covered].iter_mut().zip(&src[..covered]) {
            *d = convert(v);
        }
        dst[covered..].fill(0.0);
        return;
    }
    let mut idx = vec![0usize; shape.len()];
    for d in dst.iter_mut() {
        let off: usize = idx.iter().zip(strides).map(|(i, s)| i * s).sum();
        *d = src.get(off).map_or(0.0, |&v| convert(v));
        for axis in (0..shape.len()).rev() {
            idx[axis] += 1;
            if idx[axis] < shape[axis] {
                break;
            }
            idx[axis] = 0;
        }
    }
}

struct WarmModel {
    path: PathBuf,
    function: Option<String>,
    model: Retained<AnyObject>,
}

// why: MLModel is an immutable, reference-counted Objective-C object and every prediction runs under COREML_LOCK,
// so moving the retained pointer between threads never races
unsafe impl Send for WarmModel {}

static WARM_MODELS: Mutex<Vec<WarmModel>> = Mutex::new(Vec::new());

fn keep_models_warm(placement: Placement) -> bool {
    placement.stays_loaded || std::env::var_os(super::WORKER_ENV).is_some()
}

unsafe fn model_for(path: &Path, function: Option<&str>, placement: Placement) -> Result<Retained<AnyObject>, String> {
    if !keep_models_warm(placement) {
        return unsafe { load_model(path, function, placement.units) };
    }
    let mut warm = WARM_MODELS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = warm.iter().find(|m| m.path == path && m.function.as_deref() == function) {
        return Ok(found.model.clone());
    }
    let model = unsafe { load_model(path, function, placement.units) }?;
    warm.push(WarmModel { path: path.to_path_buf(), function: function.map(str::to_string), model: model.clone() });
    Ok(model)
}

unsafe fn load_model(path: &Path, function: Option<&str>, units: isize) -> Result<Retained<AnyObject>, String> {
    let path_str = path.to_str().ok_or("invalid model path")?;
    let config: Retained<AnyObject> = unsafe { msg_send![class!(MLModelConfiguration), new] };
    let _: () = unsafe { msg_send![&*config, setComputeUnits: units] };
    if let Some(name) = function {
        let fn_ns = NSString::from_str(name);
        let _: () = unsafe { msg_send![&*config, setFunctionName: &*fn_ns] };
    }
    let url_ns = NSString::from_str(path_str);
    let url: Retained<AnyObject> = unsafe { msg_send![class!(NSURL), fileURLWithPath: &*url_ns] };
    let mut err: *mut AnyObject = std::ptr::null_mut();
    let model: Option<Retained<AnyObject>> = unsafe {
        msg_send![
            class!(MLModel),
            modelWithContentsOfURL: &*url,
            configuration: &*config,
            error: &mut err
        ]
    };
    model.ok_or_else(|| unsafe { ns_error_text(err) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coreml_depth_matches_gate4_fixture() {
        let prov = CoreMlDepthProvider::default_location();
        if !prov.available() {
            return;
        }
        let bench_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.scratch/physical-film/coreml_bench");
        let in_path = bench_dir.join("R0016808_frame_1x3x1024x1536.f16");
        let want_path = bench_dir.join("R0016808_inverse_depth_1x1024x1536.f32");
        if !in_path.exists() || !want_path.exists() {
            return;
        }
        let in_bytes = std::fs::read(&in_path).unwrap();
        let input_f16: Vec<u16> = in_bytes.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
        let want_bytes = std::fs::read(&want_path).unwrap();
        let want: Vec<f32> = want_bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();

        let (got, shape) = predict_tensor(&prov.depth_model_path(), Some("res_1536x1024"), &input_f16, [1, 3, 1024, 1536], "inverse_depth").unwrap();
        assert_eq!(shape, vec![1, 1024, 1536]);
        assert_eq!(got.len(), want.len());
        let max_diff = got.iter().zip(&want).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_diff < 1e-5, "Core ML objc2 bridge mismatch: max_diff = {max_diff}");
    }

    #[test]
    fn row_parallel_cover_crop_matches_per_pixel_bilinear_sampling() {
        let (sw, sh, tw, th) = (97usize, 61usize, 48usize, 40usize);
        let rgba: Vec<u8> = (0..sw * sh * 4).map(|i| (i * 2_654_435_761usize % 251) as u8).collect();
        let (got, full_w, full_h, ox, oy) = cover_crop_nchw_f16(&rgba, sw, sh, tw, th);
        let (sx, sy) = (sw as f32 / full_w as f32, sh as f32 / full_h as f32);
        for j in 0..th {
            let fy = (((oy + j) as f32 + 0.5) * sy - 0.5).clamp(0.0, (sh - 1) as f32);
            let (y0, ty) = (fy.floor() as usize, fy - fy.floor());
            let y1 = (y0 + 1).min(sh - 1);
            for i in 0..tw {
                let fx = (((ox + i) as f32 + 0.5) * sx - 0.5).clamp(0.0, (sw - 1) as f32);
                let (x0, tx) = (fx.floor() as usize, fx - fx.floor());
                let x1 = (x0 + 1).min(sw - 1);
                for c in 0..3 {
                    let at = |x: usize, y: usize| f32::from(rgba[(y * sw + x) * 4 + c]);
                    let lo = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * tx;
                    let hi = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * tx;
                    assert_eq!(got[c * tw * th + j * tw + i], f32_to_f16((lo + (hi - lo) * ty) / 255.0), "{i},{j},{c}");
                }
            }
        }
    }

    #[test]
    fn fast_relative_depth_lands_on_the_metric_scale_nearest_first_with_sky_at_the_cap() {
        let relative: Vec<f32> = (0..100).map(|i| if i < 10 { 0.0 } else { i as f32 }).collect();
        let metres = metres_from_relative(&relative);
        assert!(metres[..10].iter().all(|&m| m == Z_CAP_M));
        assert!(metres[10..].windows(2).all(|w| w[0] > w[1]), "nearer as inverse depth grows");
        assert!((metres[98] - FAST_NEAR_M).abs() < 0.05, "{}", metres[98]);
        assert!((metres[12] - FAST_FAR_M).abs() < 0.5, "{}", metres[12]);
        let provider = FastDepthProvider::default_location();
        if provider.available() {
            let rgba: Vec<u8> = (0..768 * 512 * 4).map(|i| ((i / 4 / 768) % 256) as u8).collect();
            let map = provider.estimate(&rgba, 768, 512, Some(28.0)).expect("fast depth");
            assert_eq!((map.width, map.height), (518, 345));
            assert!(map.metres.iter().all(|m| m.is_finite() && (Z_MIN_M..=Z_CAP_M).contains(m)));
        }
    }

    #[test]
    fn coreml_fov_and_background_estimate() {
        let prov = CoreMlDepthProvider::default_location();
        if !prov.available() {
            return;
        }
        let rgba = vec![128u8; 768 * 512 * 4];
        let f_px = crate::perf::background(|| prov.estimate_fov_f_px(&rgba, 768, 512, 1536, 1024, false));
        assert!(f_px.is_some(), "landscape FOV model failed");
        let f_px_p = crate::perf::background(|| prov.estimate_fov_f_px(&rgba, 512, 768, 1024, 1536, true));
        assert!(f_px_p.is_some(), "portrait FOV model failed");
    }
}
