use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

use filmlab_engine::darkroom::{Face, SceneSemantics, SemanticKind, SemanticPlane, TIER_VISION};
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{class, msg_send};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use super::SemanticProvider;
use crate::cache;

#[link(name = "Vision", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferLockBaseAddress(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: *mut c_void, unlock_flags: u64) -> i32;
    fn CVPixelBufferGetWidth(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: *mut c_void) -> *const c_void;
    fn CVPixelBufferGetPixelFormatType(pixel_buffer: *mut c_void) -> u32;
    fn CVPixelBufferRelease(pixel_buffer: *mut c_void);
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGDataProviderCreateWithData(
        info: *mut c_void,
        data: *const c_void,
        size: usize,
        release_data: Option<unsafe extern "C" fn(*mut c_void, *const c_void, usize)>,
    ) -> *mut c_void;
    fn CGDataProviderRelease(provider: *mut c_void);
    fn CGImageCreate(
        width: usize,
        height: usize,
        bits_per_component: usize,
        bits_per_pixel: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
        provider: *mut c_void,
        decode: *const f64,
        should_interpolate: bool,
        intent: i32,
    ) -> *mut c_void;
    fn CGImageRelease(image: *mut c_void);
}

const PIXEL_FORMAT_ONE_COMPONENT_8: u32 = u32::from_be_bytes(*b"L008");
const PIXEL_FORMAT_ONE_COMPONENT_32F: u32 = u32::from_be_bytes(*b"L00f");
const PIXEL_FORMAT_ONE_COMPONENT_16F: u32 = u32::from_be_bytes(*b"L00h");
const LOCK_READ_ONLY: u64 = 1;
const BITMAP_ALPHA_LAST: u32 = 1;
const NS_NOT_FOUND: usize = isize::MAX as usize;
const MAX_PEOPLE: usize = 12;
const INSTANCE_CACHE_CAP: usize = 16;
const FACE_PERSON_MIN_ALPHA: u8 = 64;
const MASK_INSIDE: u8 = 127;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FaceFeaturePolygons {
    pub left_eye: Vec<[f32; 2]>,
    pub right_eye: Vec<[f32; 2]>,
    pub outer_lips: Vec<[f32; 2]>,
    pub inner_lips: Vec<[f32; 2]>,
    pub left_brow: Vec<[f32; 2]>,
    pub right_brow: Vec<[f32; 2]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PersonInstance {
    pub index: usize,
    pub box_norm: [f32; 4],
    pub alpha: Vec<u8>,
    pub face_indices: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VisionInstances {
    pub width: usize,
    pub height: usize,
    pub person_instances: Vec<PersonInstance>,
    pub fg_instance_ids: Vec<u8>,
    pub face_features: Vec<FaceFeaturePolygons>,
}

impl VisionInstances {
    fn pixel(&self, u: f32, v: f32) -> Option<usize> {
        if self.width == 0 || self.height == 0 || !u.is_finite() || !v.is_finite() {
            return None;
        }
        let x = ((u.clamp(0.0, 1.0) * self.width as f32) as usize).min(self.width - 1);
        let y = ((v.clamp(0.0, 1.0) * self.height as f32) as usize).min(self.height - 1);
        Some(y * self.width + x)
    }

    pub fn fg_instance_at(&self, u: f32, v: f32) -> u8 {
        self.pixel(u, v).and_then(|i| self.fg_instance_ids.get(i).copied()).unwrap_or(0)
    }

    pub fn person_at(&self, u: f32, v: f32) -> Option<&PersonInstance> {
        let i = self.pixel(u, v)?;
        self.person_instances
            .iter()
            .filter(|p| p.alpha.get(i).is_some_and(|&a| a > MASK_INSIDE))
            .max_by_key(|p| p.alpha[i])
    }
}

static INSTANCE_CACHE: Mutex<VecDeque<(u64, Arc<VisionInstances>)>> = Mutex::new(VecDeque::new());

pub fn cached_instances(path: &Path) -> Option<Arc<VisionInstances>> {
    let key = cache::key(path)?.raw();
    let mut entries = INSTANCE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let at = entries.iter().position(|(k, _)| *k == key)?;
    let entry = entries.remove(at)?;
    let found = Arc::clone(&entry.1);
    entries.push_back(entry);
    Some(found)
}

pub fn remember_instances(path: &Path, instances: VisionInstances) -> Arc<VisionInstances> {
    let shared = Arc::new(instances);
    if let Some(key) = cache::key(path) {
        remember_key(key.raw(), Arc::clone(&shared));
    }
    shared
}

fn remember_key(key: u64, instances: Arc<VisionInstances>) {
    let mut entries = INSTANCE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    entries.retain(|(k, _)| *k != key);
    entries.push_back((key, instances));
    while entries.len() > INSTANCE_CACHE_CAP {
        entries.pop_front();
    }
}

pub fn forget_instances() {
    INSTANCE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub fn instances_for_file(path: &Path, rgba: &[u8], w: usize, h: usize) -> Result<Arc<VisionInstances>, String> {
    if let Some(found) = cached_instances(path) {
        return Ok(found);
    }
    let (_, instances) = AppleVisionProvider.analyse_with_instances(rgba, w, h)?;
    Ok(remember_instances(path, instances))
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

unsafe impl objc2::encode::Encode for CgPoint {
    const ENCODING: objc2::encode::Encoding = objc2::encode::Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

unsafe impl objc2::encode::RefEncode for CgPoint {
    const ENCODING_REF: objc2::encode::Encoding = objc2::encode::Encoding::Pointer(&<Self as objc2::encode::Encode>::ENCODING);
}

unsafe impl objc2::encode::Encode for CgSize {
    const ENCODING: objc2::encode::Encoding = objc2::encode::Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

unsafe impl objc2::encode::Encode for CgRect {
    const ENCODING: objc2::encode::Encoding = objc2::encode::Encoding::Struct("CGRect", &[CgPoint::ENCODING, CgSize::ENCODING]);
}

#[repr(C)]
struct CgImageRef {
    _opaque: [u8; 0],
}

unsafe impl objc2::encode::RefEncode for CgImageRef {
    const ENCODING_REF: objc2::encode::Encoding = objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct("CGImage", &[]));
}

#[repr(C)]
struct CvBufferRef {
    _opaque: [u8; 0],
}

unsafe impl objc2::encode::RefEncode for CvBufferRef {
    const ENCODING_REF: objc2::encode::Encoding = objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct("__CVBuffer", &[]));
}

struct OwnedCgImage(*mut c_void);

impl Drop for OwnedCgImage {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CGImageRelease(self.0) };
        }
    }
}

fn make_cg_image(rgba: &[u8], w: usize, h: usize) -> Result<OwnedCgImage, String> {
    if w == 0 || h == 0 || rgba.len() != w * h * 4 {
        return Err("invalid RGBA buffer for Vision".into());
    }
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        if space.is_null() {
            return Err("CGColorSpaceCreateDeviceRGB failed".into());
        }
        let provider = CGDataProviderCreateWithData(ptr::null_mut(), rgba.as_ptr().cast(), rgba.len(), None);
        if provider.is_null() {
            CGColorSpaceRelease(space);
            return Err("CGDataProviderCreateWithData failed".into());
        }
        let img = CGImageCreate(w, h, 8, 32, w * 4, space, BITMAP_ALPHA_LAST, provider, ptr::null(), true, 0);
        CGDataProviderRelease(provider);
        CGColorSpaceRelease(space);
        if img.is_null() {
            return Err("CGImageCreate failed".into());
        }
        Ok(OwnedCgImage(img))
    }
}

fn read_pixel_buffer_ids(buf: *mut c_void, dst_w: usize, dst_h: usize) -> Option<Vec<u8>> {
    if buf.is_null() || dst_w == 0 || dst_h == 0 {
        return None;
    }
    unsafe {
        if CVPixelBufferLockBaseAddress(buf, LOCK_READ_ONLY) != 0 {
            return None;
        }
        let sw = CVPixelBufferGetWidth(buf);
        let sh = CVPixelBufferGetHeight(buf);
        let stride = CVPixelBufferGetBytesPerRow(buf);
        let base = CVPixelBufferGetBaseAddress(buf);
        let fmt = CVPixelBufferGetPixelFormatType(buf);
        let out = (!base.is_null() && sw > 0 && sh > 0 && fmt == PIXEL_FORMAT_ONE_COMPONENT_8).then(|| {
            let bytes = base.cast::<u8>();
            let cols: Vec<usize> = (0..dst_w).map(|i| ((i * sw) / dst_w).min(sw - 1)).collect();
            let mut ids = vec![0u8; dst_w * dst_h];
            for (j, row_out) in ids.chunks_exact_mut(dst_w).enumerate() {
                let sy = ((j * sh) / dst_h).min(sh - 1);
                let row = std::slice::from_raw_parts(bytes.add(sy * stride), sw);
                for (dst, &sx) in row_out.iter_mut().zip(&cols) {
                    *dst = row[sx];
                }
            }
            ids
        });
        CVPixelBufferUnlockBaseAddress(buf, LOCK_READ_ONLY);
        out
    }
}

fn read_pixel_buffer_u8(buf: *mut c_void, dst_w: usize, dst_h: usize) -> Option<Vec<u8>> {
    if buf.is_null() || dst_w == 0 || dst_h == 0 {
        return None;
    }
    unsafe {
        if CVPixelBufferLockBaseAddress(buf, LOCK_READ_ONLY) != 0 {
            return None;
        }
        let sw = CVPixelBufferGetWidth(buf);
        let sh = CVPixelBufferGetHeight(buf);
        let stride = CVPixelBufferGetBytesPerRow(buf);
        let base = CVPixelBufferGetBaseAddress(buf);
        let fmt = CVPixelBufferGetPixelFormatType(buf);
        let out = if base.is_null() || sw == 0 || sh == 0 {
            None
        } else {
            let mut src = vec![0u8; sw * sh];
            if fmt == PIXEL_FORMAT_ONE_COMPONENT_8 {
                let bytes = base.cast::<u8>();
                for y in 0..sh {
                    let row = std::slice::from_raw_parts(bytes.add(y * stride), sw);
                    src[y * sw..(y + 1) * sw].copy_from_slice(row);
                }
            } else if fmt == PIXEL_FORMAT_ONE_COMPONENT_32F {
                let bytes = base.cast::<u8>();
                for y in 0..sh {
                    let row = std::slice::from_raw_parts(bytes.add(y * stride).cast::<f32>(), sw);
                    for (x, &v) in row.iter().enumerate() {
                        src[y * sw + x] = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                    }
                }
            } else if fmt == PIXEL_FORMAT_ONE_COMPONENT_16F {
                let bytes = base.cast::<u8>();
                for y in 0..sh {
                    let row = std::slice::from_raw_parts(bytes.add(y * stride).cast::<u16>(), sw);
                    for (x, &h16) in row.iter().enumerate() {
                        let v = crate::depth::f16_to_f32(h16);
                        src[y * sw + x] = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                    }
                }
            } else {
                let bytes = base.cast::<u8>();
                for y in 0..sh {
                    let row = std::slice::from_raw_parts(bytes.add(y * stride), sw);
                    src[y * sw..(y + 1) * sw].copy_from_slice(row);
                }
            }
            Some(if sw == dst_w && sh == dst_h { src } else { resize_mask(&src, sw, sh, dst_w, dst_h) })
        };
        CVPixelBufferUnlockBaseAddress(buf, LOCK_READ_ONLY);
        out
    }
}

fn resize_mask(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if sw < 2 || sh < 2 || dw == 0 || dh == 0 {
        return vec![0; dw * dh];
    }
    let mut out = vec![0u8; dw * dh];
    let sx = (sw - 1) as f32 / dw.saturating_sub(1).max(1) as f32;
    let sy = (sh - 1) as f32 / dh.saturating_sub(1).max(1) as f32;
    for j in 0..dh {
        let fy = j as f32 * sy;
        let iy = (fy.floor() as usize).min(sh - 2);
        let ty = fy - iy as f32;
        for i in 0..dw {
            let fx = i as f32 * sx;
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

unsafe fn extract_region_points(region: *mut AnyObject, bbox: CgRect) -> Vec<[f32; 2]> {
    if region.is_null() {
        return Vec::new();
    }
    let count: usize = unsafe { msg_send![region, pointCount] };
    if count == 0 {
        return Vec::new();
    }
    let ptr: *const CgPoint = unsafe { msg_send![region, normalizedPoints] };
    if ptr.is_null() {
        return Vec::new();
    }
    let pts = unsafe { std::slice::from_raw_parts(ptr, count) };
    pts.iter()
        .map(|p| {
            let u = (bbox.origin.x + p.x * bbox.size.width).clamp(0.0, 1.0) as f32;
            let v_bl = (bbox.origin.y + p.y * bbox.size.height).clamp(0.0, 1.0) as f32;
            [u, 1.0 - v_bl]
        })
        .collect()
}

unsafe fn landmark_features(landmarks: *mut AnyObject, bbox: CgRect) -> (FaceFeaturePolygons, Vec<[f32; 2]>) {
    if landmarks.is_null() {
        return (FaceFeaturePolygons::default(), Vec::new());
    }
    let contour: *mut AnyObject = unsafe { msg_send![landmarks, faceContour] };
    let left_brow: *mut AnyObject = unsafe { msg_send![landmarks, leftEyebrow] };
    let right_brow: *mut AnyObject = unsafe { msg_send![landmarks, rightEyebrow] };
    let left_eye: *mut AnyObject = unsafe { msg_send![landmarks, leftEye] };
    let right_eye: *mut AnyObject = unsafe { msg_send![landmarks, rightEye] };
    let outer_lips: *mut AnyObject = unsafe { msg_send![landmarks, outerLips] };
    let inner_lips: *mut AnyObject = unsafe { msg_send![landmarks, innerLips] };
    let features = unsafe {
        FaceFeaturePolygons {
            left_eye: extract_region_points(left_eye, bbox),
            right_eye: extract_region_points(right_eye, bbox),
            outer_lips: extract_region_points(outer_lips, bbox),
            inner_lips: extract_region_points(inner_lips, bbox),
            left_brow: extract_region_points(left_brow, bbox),
            right_brow: extract_region_points(right_brow, bbox),
        }
    };
    (features, unsafe { extract_region_points(contour, bbox) })
}

fn mask_box(alpha: &[u8], w: usize, h: usize) -> Option<[f32; 4]> {
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
    for (y, row) in alpha.chunks_exact(w.max(1)).take(h).enumerate() {
        for (x, &a) in row.iter().enumerate() {
            if a > MASK_INSIDE {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    (x0 <= x1 && y0 <= y1).then(|| {
        let (wf, hf) = (w as f32, h as f32);
        [x0 as f32 / wf, y0 as f32 / hf, (x1 + 1 - x0) as f32 / wf, (y1 + 1 - y0) as f32 / hf]
    })
}

fn assign_people(mut people: Vec<PersonInstance>, faces: &[Face], w: usize, h: usize) -> Vec<PersonInstance> {
    for (fi, face) in faces.iter().enumerate() {
        let [bx, by, bw, bh] = face.box_norm;
        let x = (((bx + 0.5 * bw) * w as f32) as usize).min(w.saturating_sub(1));
        let y = (((by + 0.5 * bh) * h as f32) as usize).min(h.saturating_sub(1));
        let at = y * w + x;
        let owner = people
            .iter_mut()
            .filter(|p| p.alpha.get(at).is_some_and(|&a| a >= FACE_PERSON_MIN_ALPHA))
            .max_by_key(|p| p.alpha[at]);
        if let Some(p) = owner {
            p.face_indices.push(fi);
        }
    }
    people.sort_by(|a, b| (a.box_norm[0] + 0.5 * a.box_norm[2]).total_cmp(&(b.box_norm[0] + 0.5 * b.box_norm[2])));
    for (i, p) in people.iter_mut().enumerate() {
        p.index = i;
    }
    people
}

unsafe fn index_set_members(set: *mut AnyObject) -> Vec<usize> {
    let mut out = Vec::new();
    if set.is_null() {
        return out;
    }
    let mut i: usize = unsafe { msg_send![set, firstIndex] };
    while i != NS_NOT_FOUND && out.len() < MAX_PEOPLE {
        out.push(i);
        i = unsafe { msg_send![set, indexGreaterThanIndex: i] };
    }
    out
}

unsafe fn detect_people(handler: &AnyObject, w: usize, h: usize) -> Vec<PersonInstance> {
    let Some(cls) = AnyClass::get(c"VNGeneratePersonInstanceMaskRequest") else { return Vec::new() };
    let req: Retained<AnyObject> = unsafe { msg_send![cls, new] };
    let reqs = NSArray::from_slice(&[&*req]);
    let mut err: *mut AnyObject = ptr::null_mut();
    let ok: Bool = unsafe { msg_send![handler, performRequests: &*reqs, error: &mut err] };
    if !ok.as_bool() {
        return Vec::new();
    }
    let results: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![&*req, results] };
    let Some(obs) = results.and_then(|arr| arr.firstObject()) else { return Vec::new() };
    let all: *mut AnyObject = unsafe { msg_send![&*obs, allInstances] };
    let mut people = Vec::new();
    for instance in unsafe { index_set_members(all) } {
        let single: Retained<AnyObject> = unsafe { msg_send![class!(NSIndexSet), indexSetWithIndex: instance] };
        let mut mask_err: *mut AnyObject = ptr::null_mut();
        let pb: *mut CvBufferRef = unsafe {
            msg_send![
                &*obs,
                generateScaledMaskForImageForInstances: &*single,
                fromRequestHandler: handler,
                error: &mut mask_err
            ]
        };
        let pb = pb.cast::<c_void>();
        let alpha = read_pixel_buffer_u8(pb, w, h);
        if !pb.is_null() {
            unsafe { CVPixelBufferRelease(pb) };
        }
        if let Some(alpha) = alpha.filter(|a| plane_nonempty(a))
            && let Some(box_norm) = mask_box(&alpha, w, h)
        {
            people.push(PersonInstance { index: instance, box_norm, alpha, face_indices: Vec::new() });
        }
    }
    people
}

fn build_face_hull(contour: &[[f32; 2]], brows: &[[f32; 2]], bbox: [f32; 4]) -> ([[f32; 2]; 8], u8) {
    let mut pts: Vec<[f32; 2]> = Vec::new();
    if contour.len() >= 5 {
        let step = (contour.len() / 5).max(1);
        for p in contour.iter().step_by(step).take(5) {
            pts.push(*p);
        }
        if !brows.is_empty() {
            let mut left = brows[0];
            let mut right = brows[0];
            for &p in brows {
                if p[0] < left[0] {
                    left = p;
                }
                if p[0] > right[0] {
                    right = p;
                }
            }
            let top_y = (left[1].min(right[1]) - 0.14 * bbox[3]).clamp(0.0, 1.0);
            pts.push([right[0], top_y]);
            pts.push([0.5 * (left[0] + right[0]), (top_y - 0.04 * bbox[3]).clamp(0.0, 1.0)]);
            pts.push([left[0], top_y]);
        }
    }
    if pts.len() < 3 {
        return ([[0.0; 2]; 8], 0);
    }
    let cx: f32 = pts.iter().map(|p| p[0]).sum::<f32>() / pts.len() as f32;
    let cy: f32 = pts.iter().map(|p| p[1]).sum::<f32>() / pts.len() as f32;
    pts.sort_by(|a, b| {
        let aa = (a[1] - cy).atan2(a[0] - cx);
        let ba = (b[1] - cy).atan2(b[0] - cx);
        aa.total_cmp(&ba)
    });
    let mut hull = [[0.0f32; 2]; 8];
    let n = pts.len().min(8);
    hull[..n].copy_from_slice(&pts[..n]);
    (hull, n as u8)
}

fn skin_chroma_score(r: u8, g: u8, b: u8) -> f32 {
    let rf = f32::from(r) / 255.0;
    let gf = f32::from(g) / 255.0;
    let bf = f32::from(b) / 255.0;
    let y = 0.299 * rf + 0.587 * gf + 0.114 * bf;
    if !(0.04..=0.96).contains(&y) {
        return 0.0;
    }
    let cb = -0.168_736 * rf - 0.331_264 * gf + 0.5 * bf;
    let cr = 0.5 * rf - 0.418_688 * gf - 0.081_312 * bf;
    let cb_ok = 1.0 - (((cb + 0.08).abs() - 0.10).max(0.0) / 0.08).clamp(0.0, 1.0);
    let cr_ok = 1.0 - (((cr - 0.09).abs() - 0.11).max(0.0) / 0.08).clamp(0.0, 1.0);
    let warm_ok = if rf + 0.03 >= bf { 1.0 } else { 0.3 };
    (cb_ok * cr_ok * warm_ok).clamp(0.0, 1.0)
}

fn derive_skin_plane(rgba: &[u8], w: usize, h: usize, faces: &[Face], person: Option<&[u8]>) -> Option<Vec<u8>> {
    if faces.is_empty() || rgba.len() != w * h * 4 {
        return None;
    }
    let mut out = vec![0u8; w * h];
    let inv_w = 1.0 / w.saturating_sub(1).max(1) as f32;
    let inv_h = 1.0 / h.saturating_sub(1).max(1) as f32;
    let mut nonzero = 0usize;
    for j in 0..h {
        let v = j as f32 * inv_h;
        for i in 0..w {
            let u = i as f32 * inv_w;
            let idx = j * w + i;
            let mut core = 0.0f32;
            let mut near_face = 0.0f32;
            for f in faces {
                let c = f.contains_core(u, v);
                if c > core {
                    core = c;
                }
                let [bx, by, bw, bh] = f.box_norm;
                let cx = bx + 0.5 * bw;
                let cy = by + 0.72 * bh;
                let dx = (u - cx) / (bw * 1.15).max(1e-3);
                let dy = (v - cy) / (bh * 1.35).max(1e-3);
                let d2 = dx * dx + dy * dy;
                if d2 < 1.0 {
                    near_face = near_face.max((1.0 - d2) * f.reliability);
                }
            }
            let p_alpha = person.map_or(0.0, |pm| f32::from(pm[idx]) / 255.0);
            let chroma = if core > 0.0 || (near_face > 0.0 && p_alpha > 0.15) {
                let px = idx * 4;
                skin_chroma_score(rgba[px], rgba[px + 1], rgba[px + 2])
            } else {
                0.0
            };
            let s = (core * (0.65 + 0.35 * chroma)).max(near_face * p_alpha * chroma * 0.85).clamp(0.0, 1.0);
            let b = (s * 255.0).round() as u8;
            if b > 16 {
                nonzero += 1;
            }
            out[idx] = b;
        }
    }
    (nonzero >= 32).then_some(out)
}

fn plane_nonempty(alpha: &[u8]) -> bool {
    alpha.iter().filter(|&&v| v > 20).count() >= 64
}

pub struct AppleVisionProvider;

impl SemanticProvider for AppleVisionProvider {
    fn tier(&self) -> u8 {
        TIER_VISION
    }

    fn available(&self) -> bool {
        AnyClass::get(c"VNImageRequestHandler").is_some()
    }

    fn analyse(&self, rgba: &[u8], w: usize, h: usize) -> Result<SceneSemantics, String> {
        run_guarded(rgba, w, h, false).map(|(semantics, _)| semantics)
    }
}

impl AppleVisionProvider {
    pub fn analyse_with_instances(&self, rgba: &[u8], w: usize, h: usize) -> Result<(SceneSemantics, VisionInstances), String> {
        run_guarded(rgba, w, h, true)
    }
}

fn run_guarded(rgba: &[u8], w: usize, h: usize, want_people: bool) -> Result<(SceneSemantics, VisionInstances), String> {
    let cg = make_cg_image(rgba, w, h)?;
    let _lane = crate::model_queue::lock_for_neural_engine(crate::model_queue::Priority::SceneVision, None).ok_or("Vision cancelled")?;
    let res = autoreleasepool(|_| unsafe {
        objc2::exception::catch(std::panic::AssertUnwindSafe(|| run_vision(cg.0, rgba, w, h, want_people)))
    });
    match res {
        Ok(inner) => inner,
        Err(_) => Err("Vision raised an Objective-C exception".into()),
    }
}

unsafe fn run_vision(cg_image: *mut c_void, rgba: &[u8], w: usize, h: usize, want_people: bool) -> Result<(SceneSemantics, VisionInstances), String> {
    let options = NSDictionary::<NSString, AnyObject>::new();
    let handler_alloc: Allocated<AnyObject> = unsafe { msg_send![class!(VNImageRequestHandler), alloc] };
    let handler: Retained<AnyObject> = unsafe { msg_send![handler_alloc, initWithCGImage: cg_image.cast::<CgImageRef>(), options: &*options] };

    let face_req: Retained<AnyObject> = unsafe { msg_send![class!(VNDetectFaceLandmarksRequest), new] };
    let qual_req: Retained<AnyObject> = unsafe { msg_send![class!(VNDetectFaceCaptureQualityRequest), new] };
    let class_req: Retained<AnyObject> = unsafe { msg_send![class!(VNClassifyImageRequest), new] };

    let person_req: Option<Retained<AnyObject>> = AnyClass::get(c"VNGeneratePersonSegmentationRequest").map(|cls| {
        let req: Retained<AnyObject> = unsafe { msg_send![cls, new] };
        let _: () = unsafe { msg_send![&*req, setQualityLevel: 0usize] };
        req
    });

    let fg_req: Option<Retained<AnyObject>> = AnyClass::get(c"VNGenerateForegroundInstanceMaskRequest").map(|cls| unsafe { msg_send![cls, new] });

    let mut req_ptrs: Vec<&AnyObject> = vec![&*face_req, &*qual_req, &*class_req];
    if let Some(p) = &person_req {
        req_ptrs.push(&**p);
    }
    let requests = NSArray::from_slice(&req_ptrs);

    let mut err: *mut AnyObject = ptr::null_mut();
    let ok: Bool = unsafe { msg_send![&*handler, performRequests: &*requests, error: &mut err] };
    if !ok.as_bool() {
        let msg = if err.is_null() {
            "VNImageRequestHandler failed".into()
        } else {
            let desc: Retained<NSString> = unsafe { msg_send![err, localizedDescription] };
            desc.to_string()
        };
        return Err(msg);
    }

    if let Some(fg) = &fg_req {
        let fg_reqs = NSArray::from_slice(&[&**fg]);
        let mut fg_err: *mut AnyObject = ptr::null_mut();
        let _: Bool = unsafe { msg_send![&*handler, performRequests: &*fg_reqs, error: &mut fg_err] };
    }

    let mut qualities: Vec<(CgRect, f32)> = Vec::new();
    let qual_results: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![&*qual_req, results] };
    if let Some(arr) = qual_results {
        for obs in arr.iter() {
            let bbox: CgRect = unsafe { msg_send![&*obs, boundingBox] };
            let qnum: Option<Retained<NSNumber>> = unsafe { msg_send![&*obs, faceCaptureQuality] };
            let q = qnum.map_or(0.6, |n| n.as_f32()).clamp(0.0, 1.0);
            qualities.push((bbox, q));
        }
    }

    let mut faces = Vec::new();
    let mut face_features = Vec::new();
    let face_results: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![&*face_req, results] };
    if let Some(arr) = face_results {
        for obs in arr.iter() {
            let conf: f32 = unsafe { msg_send![&*obs, confidence] };
            let bbox: CgRect = unsafe { msg_send![&*obs, boundingBox] };
            let box_norm = [
                bbox.origin.x.clamp(0.0, 1.0) as f32,
                (1.0 - bbox.origin.y - bbox.size.height).clamp(0.0, 1.0) as f32,
                bbox.size.width.clamp(0.0, 1.0) as f32,
                bbox.size.height.clamp(0.0, 1.0) as f32,
            ];
            if box_norm[2] < 0.015 || box_norm[3] < 0.015 {
                continue;
            }
            let yaw_num: Option<Retained<NSNumber>> = unsafe { msg_send![&*obs, yaw] };
            let yaw = yaw_num.map_or(0.0, |n| n.as_f32());
            let quality = qualities
                .iter()
                .min_by(|(a, _), (b, _)| {
                    let da = (a.origin.x - bbox.origin.x).hypot(a.origin.y - bbox.origin.y);
                    let db = (b.origin.x - bbox.origin.x).hypot(b.origin.y - bbox.origin.y);
                    da.total_cmp(&db)
                })
                .map_or(0.6, |(_, q)| *q);
            let landmarks: *mut AnyObject = unsafe { msg_send![&*obs, landmarks] };
            let (features, contour) = unsafe { landmark_features(landmarks, bbox) };
            let (hull, hull_len) = if landmarks.is_null() {
                ([[0.0; 2]; 8], 0)
            } else {
                let brows: Vec<[f32; 2]> = features.left_brow.iter().chain(&features.right_brow).copied().collect();
                build_face_hull(&contour, &brows, box_norm)
            };
            let reliability = (conf.clamp(0.0, 1.0) * if hull_len >= 3 { 1.0 } else { 0.85 }).clamp(0.0, 1.0);
            faces.push(Face { box_norm, hull, hull_len, yaw, quality, reliability });
            face_features.push(features);
        }
    }

    let mut classes = Vec::new();
    let class_results: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![&*class_req, results] };
    if let Some(arr) = class_results {
        for obs in arr.iter() {
            let conf: f32 = unsafe { msg_send![&*obs, confidence] };
            if conf < 0.12 {
                continue;
            }
            let ident: Retained<NSString> = unsafe { msg_send![&*obs, identifier] };
            classes.push((ident.to_string(), conf));
            if classes.len() >= 24 {
                break;
            }
        }
    }

    let mut planes = Vec::new();
    let mut person_alpha: Option<Vec<u8>> = None;
    if let Some(preq) = &person_req {
        let results: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![&**preq, results] };
        if let Some(arr) = results
            && let Some(obs) = arr.firstObject()
        {
            let pb: *mut CvBufferRef = unsafe { msg_send![&*obs, pixelBuffer] };
            let pb = pb.cast::<c_void>();
            if let Some(alpha) = read_pixel_buffer_u8(pb, w, h)
                && plane_nonempty(&alpha)
            {
                person_alpha = Some(alpha.clone());
                planes.push(SemanticPlane { kind: SemanticKind::Person, tier: TIER_VISION, reliability: 0.90, alpha });
            }
        }
    }

    let mut fg_instance_ids = Vec::new();
    if let Some(fg) = &fg_req {
        let results: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![&**fg, results] };
        if let Some(arr) = results
            && let Some(obs) = arr.firstObject()
        {
            if want_people {
                let ids_buf: *mut CvBufferRef = unsafe { msg_send![&*obs, instanceMask] };
                let ids_buf = ids_buf.cast::<c_void>();
                fg_instance_ids = read_pixel_buffer_ids(ids_buf, w, h).unwrap_or_default();
            }
            let instances: *mut AnyObject = unsafe { msg_send![&*obs, allInstances] };
            if !instances.is_null() {
                let count: usize = unsafe { msg_send![instances, count] };
                if count > 0 {
                    let mut mask_err: *mut AnyObject = ptr::null_mut();
                    let pb: *mut CvBufferRef = unsafe {
                        msg_send![
                            &*obs,
                            generateScaledMaskForImageForInstances: instances,
                            fromRequestHandler: &*handler,
                            error: &mut mask_err
                        ]
                    };
                    let pb = pb.cast::<c_void>();
                    if let Some(alpha) = read_pixel_buffer_u8(pb, w, h)
                        && plane_nonempty(&alpha)
                    {
                        planes.push(SemanticPlane { kind: SemanticKind::Subject, tier: TIER_VISION, reliability: 0.84, alpha });
                    }
                    if !pb.is_null() {
                        unsafe { CVPixelBufferRelease(pb) };
                    }
                }
            }
        }
    }

    if let Some(skin) = derive_skin_plane(rgba, w, h, &faces, person_alpha.as_deref()) {
        planes.push(SemanticPlane { kind: SemanticKind::Skin, tier: TIER_VISION, reliability: 0.85, alpha: skin });
    }

    let person_instances = if want_people { assign_people(unsafe { detect_people(&handler, w, h) }, &faces, w, h) } else { Vec::new() };
    let instances = VisionInstances { width: w, height: h, person_instances, fg_instance_ids, face_features };

    let _ = NonNull::new(cg_image);
    Ok((SceneSemantics::new(w, h, planes, faces, classes, TIER_VISION), instances))
}
