pub mod face_parse;
pub mod frame;
pub mod matting;

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use block2::StackBlock;
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::NSString;
use rayon::prelude::*;

use crate::depth::{f16_to_f32, f32_to_f16};

#[link(name = "CoreML", kind = "framework")]
unsafe extern "C" {}

const ML_MULTI_ARRAY_FLOAT16: isize = 65552;
const ML_MULTI_ARRAY_FLOAT32: isize = 65568;
const ML_MULTI_ARRAY_FLOAT64: isize = 65600;
const MATTING_ENV: &str = "FILMLAB_MATTING_DIR";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeUnits {
    All,
    CpuAndGpu,
    CpuAndNeuralEngine,
}

impl ComputeUnits {
    fn raw(self) -> isize {
        match self {
            ComputeUnits::CpuAndGpu => 1,
            ComputeUnits::All => 2,
            ComputeUnits::CpuAndNeuralEngine => 3,
        }
    }
}

struct ModelHandle(Retained<AnyObject>);

// why: MLModel is an immutable, reference-counted Objective-C object; every use goes through the session mutex,
// so moving the retained pointer between threads never races
unsafe impl Send for ModelHandle {}

pub struct CoreMlSession {
    path: PathBuf,
    units: ComputeUnits,
    model: Mutex<ModelHandle>,
}

static SESSIONS: Mutex<Vec<Arc<CoreMlSession>>> = Mutex::new(Vec::new());

pub fn session(path: &Path, units: ComputeUnits) -> Result<Arc<CoreMlSession>, String> {
    let mut sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = sessions.iter().find(|s| s.path == path && s.units == units) {
        return Ok(Arc::clone(found));
    }
    let loaded = Arc::new(CoreMlSession::load(path, units)?);
    sessions.push(Arc::clone(&loaded));
    Ok(loaded)
}

pub fn session_on(path: &Path, preferred: ComputeUnits) -> Result<Arc<CoreMlSession>, String> {
    session(path, preferred).or_else(|refused| {
        eprintln!("ml: {} refused {preferred:?} ({refused}); running on All", path.display());
        session(path, ComputeUnits::All)
    })
}

pub fn unload_all() {
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    forget_cached_frames();
}

pub fn forget_cached_frames() {
    frame::forget_all();
    face_parse::forget_parsed();
}

pub fn matting_dir() -> Option<PathBuf> {
    let from_env = std::env::var_os(MATTING_ENV).map(PathBuf::from);
    let default = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/Filmlab/Models/matting"));
    from_env.into_iter().chain(default).find(|d| d.is_dir())
}

pub fn matting_model(file_name: &str) -> Option<PathBuf> {
    matting_dir().map(|d| d.join(file_name)).filter(|p| p.exists())
}

impl CoreMlSession {
    pub fn load(path: &Path, units: ComputeUnits) -> Result<CoreMlSession, String> {
        let path_str = path.to_str().ok_or("invalid model path")?;
        let model = guarded(|| unsafe { load_model(path_str, units) })?;
        Ok(CoreMlSession { path: path.to_path_buf(), units, model: Mutex::new(ModelHandle(model)) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn predict_f32(&self, input_name: &str, shape: &[usize], data: &[f32], output_name: &str) -> Result<Vec<f32>, String> {
        self.predict(input_name, shape, data, output_name).map(|t| t.data)
    }

    pub fn predict(&self, input_name: &str, shape: &[usize], data: &[f32], output_name: &str) -> Result<Tensor, String> {
        let expected: usize = shape.iter().product();
        if shape.is_empty() || expected != data.len() {
            return Err(format!("input {input_name} holds {} values, shape {shape:?} needs {expected}", data.len()));
        }
        let model = self.model.lock().unwrap_or_else(|e| e.into_inner());
        guarded(|| unsafe { run_prediction(&model.0, input_name, shape, data, output_name) })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tensor {
    pub shape: Vec<usize>,
    pub data: Vec<f32>,
}

fn guarded<R>(body: impl FnOnce() -> Result<R, String>) -> Result<R, String> {
    let caught = autoreleasepool(|_| objc2::exception::catch(std::panic::AssertUnwindSafe(body)));
    match caught {
        Ok(inner) => inner,
        Err(Some(exception)) => Err(format!("Core ML raised an Objective-C exception: {exception:?}")),
        Err(None) => Err("Core ML raised an Objective-C exception".into()),
    }
}

unsafe fn ns_error_text(err: *mut AnyObject) -> String {
    if err.is_null() {
        return "Core ML error".into();
    }
    let desc: Option<Retained<NSString>> = unsafe { msg_send![err, localizedDescription] };
    desc.map(|s| s.to_string()).unwrap_or_else(|| "Core ML error".into())
}

unsafe fn ns_number_array(vals: &[usize]) -> Retained<AnyObject> {
    let mut nums: Vec<Retained<AnyObject>> = Vec::with_capacity(vals.len());
    for &v in vals {
        let n: Retained<AnyObject> = unsafe { msg_send![class!(NSNumber), numberWithInteger: v as isize] };
        nums.push(n);
    }
    let ptrs: Vec<*const AnyObject> = nums.iter().map(Retained::as_ptr).collect();
    unsafe { msg_send![class!(NSArray), arrayWithObjects: ptrs.as_ptr(), count: ptrs.len()] }
}

unsafe fn read_usize_array(arr: &AnyObject) -> Vec<usize> {
    let count: usize = unsafe { msg_send![arr, count] };
    (0..count)
        .map(|i| {
            let obj: *const AnyObject = unsafe { msg_send![arr, objectAtIndex: i] };
            let v: isize = unsafe { msg_send![obj, integerValue] };
            v.max(0) as usize
        })
        .collect()
}

unsafe fn load_model(path_str: &str, units: ComputeUnits) -> Result<Retained<AnyObject>, String> {
    let config: Retained<AnyObject> = unsafe { msg_send![class!(MLModelConfiguration), new] };
    let _: () = unsafe { msg_send![&*config, setComputeUnits: units.raw()] };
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

unsafe fn input_data_type(model: &AnyObject, input_name: &str) -> isize {
    let desc: Option<Retained<AnyObject>> = unsafe { msg_send![model, modelDescription] };
    let Some(desc) = desc else { return ML_MULTI_ARRAY_FLOAT32 };
    let inputs: Option<Retained<AnyObject>> = unsafe { msg_send![&*desc, inputDescriptionsByName] };
    let Some(inputs) = inputs else { return ML_MULTI_ARRAY_FLOAT32 };
    let key = NSString::from_str(input_name);
    let feature: Option<Retained<AnyObject>> = unsafe { msg_send![&*inputs, objectForKey: &*key] };
    let Some(feature) = feature else { return ML_MULTI_ARRAY_FLOAT32 };
    let constraint: Option<Retained<AnyObject>> = unsafe { msg_send![&*feature, multiArrayConstraint] };
    let Some(constraint) = constraint else { return ML_MULTI_ARRAY_FLOAT32 };
    let dtype: isize = unsafe { msg_send![&*constraint, dataType] };
    if dtype == ML_MULTI_ARRAY_FLOAT16 { ML_MULTI_ARRAY_FLOAT16 } else { ML_MULTI_ARRAY_FLOAT32 }
}

fn strided_offsets(shape: &[usize], strides: &[usize]) -> impl Iterator<Item = usize> {
    let total: usize = shape.iter().product();
    let mut idx = vec![0usize; shape.len()];
    let shape = shape.to_vec();
    let strides = strides.to_vec();
    (0..total).map(move |_| {
        let off: usize = idx.iter().zip(&strides).map(|(i, s)| i * s).sum();
        for d in (0..shape.len()).rev() {
            idx[d] += 1;
            if idx[d] < shape[d] {
                break;
            }
            idx[d] = 0;
        }
        off
    })
}

fn is_contiguous(shape: &[usize], strides: &[usize]) -> bool {
    let mut expect = 1usize;
    for (dim, stride) in shape.iter().zip(strides).rev() {
        if *dim > 1 && *stride != expect {
            return false;
        }
        expect *= dim;
    }
    true
}

unsafe fn fill_input(arr: &AnyObject, shape: &[usize], data: &[f32], dtype: isize) {
    let write_block = StackBlock::new(|ptr: *mut c_void, size: isize, strides_obj: *const AnyObject| {
        if ptr.is_null() || size <= 0 || strides_obj.is_null() {
            return;
        }
        let strides = unsafe { read_usize_array(&*strides_obj) };
        if strides.len() != shape.len() {
            return;
        }
        let contiguous = is_contiguous(shape, &strides);
        if dtype == ML_MULTI_ARRAY_FLOAT16 {
            let dst = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u16>(), size as usize / 2) };
            if contiguous && dst.len() >= data.len() {
                for (d, &v) in dst.iter_mut().zip(data) {
                    *d = f32_to_f16(v);
                }
                return;
            }
            for (off, &v) in strided_offsets(shape, &strides).zip(data) {
                if let Some(d) = dst.get_mut(off) {
                    *d = f32_to_f16(v);
                }
            }
        } else {
            let dst = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<f32>(), size as usize / 4) };
            if contiguous && dst.len() >= data.len() {
                dst[..data.len()].copy_from_slice(data);
                return;
            }
            for (off, &v) in strided_offsets(shape, &strides).zip(data) {
                if let Some(d) = dst.get_mut(off) {
                    *d = v;
                }
            }
        }
    });
    let _: () = unsafe { msg_send![arr, getMutableBytesWithHandler: &*write_block] };
}

unsafe fn read_output(arr: &AnyObject) -> Tensor {
    let dtype: isize = unsafe { msg_send![arr, dataType] };
    let shape_obj: Retained<AnyObject> = unsafe { msg_send![arr, shape] };
    let strides_obj: Retained<AnyObject> = unsafe { msg_send![arr, strides] };
    let shape = unsafe { read_usize_array(&shape_obj) };
    let strides = unsafe { read_usize_array(&strides_obj) };
    let total: usize = shape.iter().product();
    let mut data = vec![0.0f32; total];
    let data_ptr = data.as_mut_ptr();
    let read_block = StackBlock::new(|ptr: *const c_void, size: isize| {
        if ptr.is_null() || size <= 0 || shape.len() != strides.len() {
            return;
        }
        let bytes = size as usize;
        let data = unsafe { std::slice::from_raw_parts_mut(data_ptr, total) };
        let layout = if is_contiguous(&shape, &strides) { Layout::Packed } else { Layout::Strided(&shape, &strides) };
        match dtype {
            ML_MULTI_ARRAY_FLOAT16 => {
                let src = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), bytes / 2) };
                copy_converted(data, src, layout, f16_to_f32);
            }
            ML_MULTI_ARRAY_FLOAT32 => {
                let src = unsafe { std::slice::from_raw_parts(ptr.cast::<f32>(), bytes / 4) };
                match layout {
                    Layout::Packed if src.len() >= data.len() => data.copy_from_slice(&src[..total]),
                    _ => copy_converted(data, src, layout, |v| v),
                }
            }
            ML_MULTI_ARRAY_FLOAT64 => {
                let src = unsafe { std::slice::from_raw_parts(ptr.cast::<f64>(), bytes / 8) };
                copy_converted(data, src, layout, |v| v as f32);
            }
            _ => {}
        }
    });
    let _: () = unsafe { msg_send![arr, getBytesWithHandler: &*read_block] };
    Tensor { shape, data }
}

#[derive(Clone, Copy)]
enum Layout<'a> {
    Packed,
    Strided(&'a [usize], &'a [usize]),
}

fn copy_converted<T: Copy>(dst: &mut [f32], src: &[T], layout: Layout<'_>, convert: impl Fn(T) -> f32) {
    match layout {
        Layout::Packed => {
            let covered = dst.len().min(src.len());
            for (d, &s) in dst[..covered].iter_mut().zip(&src[..covered]) {
                *d = convert(s);
            }
            dst[covered..].fill(0.0);
        }
        Layout::Strided(shape, strides) => {
            for (d, off) in dst.iter_mut().zip(strided_offsets(shape, strides)) {
                *d = src.get(off).map_or(0.0, |&s| convert(s));
            }
        }
    }
}

unsafe fn run_prediction(model: &AnyObject, input_name: &str, shape: &[usize], data: &[f32], output_name: &str) -> Result<Tensor, String> {
    let dtype = unsafe { input_data_type(model, input_name) };
    let ns_shape = unsafe { ns_number_array(shape) };
    let alloc: Allocated<AnyObject> = unsafe { msg_send![class!(MLMultiArray), alloc] };
    let mut err: *mut AnyObject = std::ptr::null_mut();
    let arr: Option<Retained<AnyObject>> = unsafe { msg_send![alloc, initWithShape: &*ns_shape, dataType: dtype, error: &mut err] };
    let arr = arr.ok_or_else(|| unsafe { ns_error_text(err) })?;
    unsafe { fill_input(&arr, shape, data, dtype) };

    let feat_val: Option<Retained<AnyObject>> = unsafe { msg_send![class!(MLFeatureValue), featureValueWithMultiArray: &*arr] };
    let feat_val = feat_val.ok_or("failed to wrap input MLMultiArray")?;
    let key_ns = NSString::from_str(input_name);
    let dict: Retained<AnyObject> = unsafe { msg_send![class!(NSDictionary), dictionaryWithObject: &*feat_val, forKey: &*key_ns] };
    let prov_alloc: Allocated<AnyObject> = unsafe { msg_send![class!(MLDictionaryFeatureProvider), alloc] };
    err = std::ptr::null_mut();
    let provider: Option<Retained<AnyObject>> = unsafe { msg_send![prov_alloc, initWithDictionary: &*dict, error: &mut err] };
    let provider = provider.ok_or_else(|| unsafe { ns_error_text(err) })?;

    err = std::ptr::null_mut();
    let out_provider: Option<Retained<AnyObject>> = unsafe { msg_send![model, predictionFromFeatures: &*provider, error: &mut err] };
    let out_provider = out_provider.ok_or_else(|| unsafe { ns_error_text(err) })?;

    let out_key = NSString::from_str(output_name);
    let out_val: Option<Retained<AnyObject>> = unsafe { msg_send![&*out_provider, featureValueForName: &*out_key] };
    let out_val = out_val.ok_or_else(|| format!("missing output feature {output_name}"))?;
    let out_arr: Option<Retained<AnyObject>> = unsafe { msg_send![&*out_val, multiArrayValue] };
    let out_arr = out_arr.ok_or_else(|| format!("output {output_name} is not an MLMultiArray"))?;
    Ok(unsafe { read_output(&out_arr) })
}

pub(crate) fn sample_rgb(rgb: &[u8], w: usize, h: usize, rect: [f64; 4], side: usize) -> Vec<u8> {
    let mut out = vec![0u8; side * side * 3];
    if w == 0 || h == 0 || rgb.len() < w * h * 3 || side == 0 {
        return out;
    }
    let max_x = (w - 1) as f64;
    let max_y = (h - 1) as f64;
    let rw = rect[2] - rect[0];
    let rh = rect[3] - rect[1];
    for j in 0..side {
        let v = rect[1] + (j as f64 + 0.5) / side as f64 * rh;
        let fy = (v * h as f64 - 0.5).clamp(0.0, max_y);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(h - 1);
        let ty = (fy - y0 as f64) as f32;
        for i in 0..side {
            let u = rect[0] + (i as f64 + 0.5) / side as f64 * rw;
            let fx = (u * w as f64 - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(w - 1);
            let tx = (fx - x0 as f64) as f32;
            let dst = (j * side + i) * 3;
            for c in 0..3 {
                let p00 = f32::from(rgb[(y0 * w + x0) * 3 + c]);
                let p10 = f32::from(rgb[(y0 * w + x1) * 3 + c]);
                let p01 = f32::from(rgb[(y1 * w + x0) * 3 + c]);
                let p11 = f32::from(rgb[(y1 * w + x1) * 3 + c]);
                let lo = p00 + (p10 - p00) * tx;
                let hi = p01 + (p11 - p01) * tx;
                out[dst + c] = (lo + (hi - lo) * ty).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

pub(crate) fn rgb_to_nchw(rgb: &[u8], side: usize, planes: usize) -> Vec<f32> {
    let plane = side * side;
    let mut out = vec![0.0f32; planes * plane];
    if plane == 0 {
        return out;
    }
    let pixels = rgb.as_chunks::<3>().0;
    let pixels = &pixels[..plane.min(pixels.len())];
    out.par_chunks_mut(plane).take(3).enumerate().for_each(|(channel, dst)| {
        dst.par_chunks_mut(side).zip(pixels.par_chunks(side)).for_each(|(row, src)| {
            for (d, px) in row.iter_mut().zip(src) {
                *d = f32::from(px[channel]) / 255.0;
            }
        });
    });
    out
}

pub(crate) fn rect_iou(a: [f64; 4], b: [f64; 4]) -> f64 {
    let ix0 = a[0].max(b[0]);
    let iy0 = a[1].max(b[1]);
    let ix1 = a[2].min(b[2]);
    let iy1 = a[3].min(b[3]);
    let inter = (ix1 - ix0).max(0.0) * (iy1 - iy0).max(0.0);
    let aa = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
    let ab = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let u = aa + ab - inter;
    if u <= 1e-9 { 0.0 } else { inter / u }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strided_offsets_walk_row_major_and_padded_layouts() {
        let packed: Vec<usize> = strided_offsets(&[2, 3], &[3, 1]).collect();
        assert_eq!(packed, vec![0, 1, 2, 3, 4, 5]);
        let padded: Vec<usize> = strided_offsets(&[2, 3], &[4, 1]).collect();
        assert_eq!(padded, vec![0, 1, 2, 4, 5, 6]);
        assert!(is_contiguous(&[1, 4, 8, 8], &[256, 64, 8, 1]));
        assert!(!is_contiguous(&[1, 4, 8, 8], &[512, 128, 16, 1]));
    }

    #[test]
    fn packed_and_strided_copies_agree() {
        let shape = [2usize, 3];
        let packed_src: Vec<f64> = (0..6).map(f64::from).collect();
        let mut packed = vec![0.0f32; 6];
        copy_converted(&mut packed, &packed_src, Layout::Packed, |v| v as f32);
        let padded_src: Vec<f64> = vec![0.0, 1.0, 2.0, -9.0, 3.0, 4.0, 5.0, -9.0];
        let mut strided = vec![0.0f32; 6];
        copy_converted(&mut strided, &padded_src, Layout::Strided(&shape, &[4, 1]), |v| v as f32);
        assert_eq!(packed, vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0]);
        assert_eq!(packed, strided);
        let mut short = vec![7.0f32; 4];
        copy_converted(&mut short, &[1.0f32, 2.0], Layout::Packed, |v| v);
        assert_eq!(short, vec![1.0, 2.0, 0.0, 0.0]);
    }

    #[test]
    fn sample_rgb_maps_rect_to_grid() {
        let (w, h) = (4usize, 2usize);
        let mut rgb = vec![0u8; w * h * 3];
        for x in 2..4 {
            for y in 0..2 {
                rgb[(y * w + x) * 3] = 200;
            }
        }
        let right = sample_rgb(&rgb, w, h, [0.5, 0.0, 1.0, 1.0], 2);
        assert!(right.as_chunks::<3>().0.iter().all(|p| p[0] == 200));
        let left = sample_rgb(&rgb, w, h, [0.0, 0.0, 0.5, 1.0], 2);
        assert!(left.as_chunks::<3>().0.iter().all(|p| p[0] == 0));
        let planes = rgb_to_nchw(&right, 2, 4);
        assert_eq!(planes.len(), 16);
        assert!((planes[0] - 200.0 / 255.0).abs() < 1e-6);
        assert!(planes[12..].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn missing_model_fails_to_load() {
        let err = CoreMlSession::load(Path::new("/nonexistent/filmlab.mlmodelc"), ComputeUnits::All);
        assert!(err.is_err());
    }
}
