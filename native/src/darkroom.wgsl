const log2of10 = bitcast<f32>(0x40549a78u);
const darkMinExp = bitcast<f32>(0x33d6bf95u);
const darkMinFirst = bitcast<f32>(0x3a83126fu);
const darkMinDyed = bitcast<f32>(0x358637bdu);
const darkMinLuma = bitcast<f32>(0x33d6bf95u);
const darkMinReach = bitcast<f32>(0x358637bdu);
const darkExpInvX = bitcast<f32>(0x43164a80u);
const darkExpInvY = bitcast<f32>(0x4314ecfau);
const darkNegMin = bitcast<f32>(0xc0d00000u);
const darkNegInvStep = bitcast<f32>(0x444ccccdu);
const darkToneMin = bitcast<f32>(0xc0800000u);
const darkToneInvStep = bitcast<f32>(0x44800000u);
const darkSilverInvStep = bitcast<f32>(0x42c80000u);
const darkTanhInvStep = bitcast<f32>(0x43800000u);
const darkHypotInvStep = bitcast<f32>(0x44000000u);
const darkSlideKnee = bitcast<f32>(0x3f4ccccdu);
const darkSlideOneMinusKnee = bitcast<f32>(0x3e4cccccu);
const darkSlideWhite = bitcast<f32>(0x3f7d70a4u);
const darkSlideMaxClamp = bitcast<f32>(0x40798938u);
const darkGamutKnee = bitcast<f32>(0x3f51eb85u);
const darkGamutOneMinusKnee = bitcast<f32>(0x3e3851ecu);
const darkSrgbLumaR = bitcast<f32>(0x3e59c6edu);
const darkSrgbLumaG = bitcast<f32>(0x3f371437u);
const darkSrgbLumaB = bitcast<f32>(0x3d93d07du);
const darkOpticsSoftLo = bitcast<f32>(0x3f47ae14u);
const darkOpticsInvSoftSpan = bitcast<f32>(0x4091745cu);
const darkHalReachR = bitcast<f32>(0x3f428f5cu);
const darkHalReachG = bitcast<f32>(0x3e570a3du);
const darkHalReachB = bitcast<f32>(0x3cf5c28fu);
const darkClampZeroFlag = 2048u;
const darkOpticsFuseFlag = 4096u;
const darkDepthLumaR = bitcast<f32>(0x3e86809du);
const darkDepthLumaG = bitcast<f32>(0x3f2d9168u);
const darkDepthLumaB = bitcast<f32>(0x3d72e48fu);
const darkDepthExt = bitcast<f32>(0x3cb43958u);
const darkDepthScat = bitcast<f32>(0x3e2e147bu);
const darkDepthShadLo = bitcast<f32>(0x3e99999au);
const darkDepthShadHi = bitcast<f32>(0x3f333333u);
const darkDepthWbG = bitcast<f32>(0x3dcccccdu);
const darkDepthWbB = bitcast<f32>(0x3f866666u);
const darkDepthMinY = bitcast<f32>(0x358637bdu);

@group(0) @binding(10) var<storage, read> phys: array<f32>;
@group(0) @binding(11) var<storage, read_write> dstHist: array<atomic<u32>>;

fn physMat3(at: u32, v: vec3f) -> vec3f {
  let x = add(add(mul(phys[at], v.x), mul(phys[at + 1u], v.y)), mul(phys[at + 2u], v.z));
  let y = add(add(mul(phys[at + 3u], v.x), mul(phys[at + 4u], v.y)), mul(phys[at + 5u], v.z));
  let z = add(add(mul(phys[at + 6u], v.x), mul(phys[at + 7u], v.y)), mul(phys[at + 8u], v.z));
  return vec3f(x, y, z);
}

fn physTable(at: u32, steps: u32, minVal: f32, invStep: f32, x: f32) -> f32 {
  let t = clamp(mul(sub(x, minVal), invStep), 0.0, f32(steps));
  let i = min(u32(floor(t)), steps - 1u);
  let frac = sub(t, f32(i));
  let lo = phys[at + i];
  return add(lo, mul(sub(phys[at + i + 1u], lo), frac));
}

fn physLog10(x: f32) -> f32 {
  return mul(fastLog2(x), log10of2);
}

fn physExp10(x: f32) -> f32 {
  return fastExp2(mul(x, log2of10));
}

fn physPow(x: f32, p: f32) -> f32 {
  return fastExp2(mul(fastLog2(x), p));
}

fn physSqrt(x: f32) -> f32 {
  if (x <= 0.0) {
    return 0.0;
  }
  return fastExp2(mul(fastLog2(x), 0.5));
}

fn physTanh(u: f32) -> f32 {
  return physTable(bitcast<u32>(phys[123u]), 2048u, 0.0, darkTanhInvStep, u);
}

fn physHypot(a: f32) -> f32 {
  return physTable(bitcast<u32>(phys[124u]), 2048u, 0.0, darkHypotInvStep, abs(a));
}

fn physScanRecord(logLight: vec3f) -> vec3f {
  let c0 = physTable(bitcast<u32>(phys[113u]), 4096u, phys[116u], phys[119u], -logLight.x);
  let c1 = physTable(bitcast<u32>(phys[114u]), 4096u, phys[117u], phys[120u], -logLight.y);
  let c2 = physTable(bitcast<u32>(phys[115u]), 4096u, phys[118u], phys[121u], -logLight.z);
  return physMat3(36u, vec3f(c0, c1, c2));
}

fn physCompressSrgb(linear: vec3f) -> vec3f {
  let luma = max(add(add(mul(darkSrgbLumaR, linear.x), mul(darkSrgbLumaG, linear.y)), mul(darkSrgbLumaB, linear.z)), darkMinLuma);
  let lowest = min(min(linear.x, linear.y), linear.z);
  let reach = div(sub(luma, lowest), luma);
  var limited = reach;
  if (reach > darkGamutKnee) {
    let over = div(sub(reach, darkGamutKnee), darkGamutOneMinusKnee);
    limited = add(darkGamutKnee, mul(darkGamutOneMinusKnee, physTanh(over)));
  }
  var keep = 1.0;
  if (reach > darkMinReach) {
    keep = div(limited, reach);
  }
  return vec3f(
    add(luma, mul(sub(linear.x, luma), keep)),
    add(luma, mul(sub(linear.y, luma), keep)),
    add(luma, mul(sub(linear.z, luma), keep)),
  );
}

fn physAboutGrey(density: vec3f) -> vec3f {
  let flags = bitcast<u32>(phys[106u]);
  let kind = flags & 3u;
  if (kind == 0u) {
    let inv = phys[97u];
    let light = cube(params.negative, vec3f(mul(density.x, inv), mul(density.y, inv), mul(density.z, inv)));
    var rec = light;
    if ((flags & 4u) != 0u) {
      let cal = physScanRecord(light);
      rec = vec3f(-cal.x, -cal.y, -cal.z);
    }
    return vec3f(sub(rec.x, phys[61u]), sub(rec.y, phys[62u]), sub(rec.z, phys[63u]));
  }
  if (kind == 2u) {
    let c = sub(mul(-phys[96u], density.x), phys[61u]);
    return vec3f(c, c, c);
  }
  return vec3f(
    sub(sub(phys[93u], density.x), phys[61u]),
    sub(sub(phys[94u], density.y), phys[62u]),
    sub(sub(phys[95u], density.z), phys[63u]),
  );
}

fn lensSample(p: vec2i, channel: u32) -> f32 {
  return max(src3[inside(params.src, p.x, p.y) * 3u + channel], 0.0);
}

fn lensChannel(p: vec2i, offset: vec2f, channel: u32, direction: i32) -> f32 {
  let whole = floor(offset);
  let base = p + vec2i(whole) * direction;
  let tx = sub(offset.x, whole.x);
  let ty = sub(offset.y, whole.y);
  let top = lerp(lensSample(base, channel), lensSample(base + vec2i(direction, 0), channel), tx);
  let bottom = lerp(lensSample(base + vec2i(0, direction), channel), lensSample(base + vec2i(direction), channel), tx);
  return lerp(top, bottom, ty);
}

@compute @workgroup_size(16, 16)
fn darkroomOpticsCa(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let dx = sub(f32(p.x), phys[128u]);
  let dy = sub(f32(p.y), phys[129u]);
  let r2 = mul(add(mul(dx, dx), mul(dy, dy)), phys[131u]);
  let shift = mul(phys[134u], r2);
  let offset = vec2f(mul(dx, shift), mul(dy, shift));
  let rgb = vec3f(lensChannel(p, offset, 0u, -1), lensSample(p, 1u), lensChannel(p, offset, 2u, 1));
  write3(id.y * params.dst.z + id.x, rgb);
}

@compute @workgroup_size(16, 16)
fn darkroomBlur3(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let vertical = (params.flags & verticalFlag) != 0u;
  let m = select(p.x, p.y, vertical);
  let n = i32(select(params.bounds.x, params.bounds.y, vertical));
  let r = i32(params.radius);
  let kerAt = params.aux.z;
  let srcLo = i32(select(params.src.x, params.src.y, vertical));
  let srcHi = srcLo + i32(select(params.src.z, params.src.w, vertical));
  let fixedPos = select(p.y, p.x, vertical);
  let fixedLo = i32(select(params.src.y, params.src.x, vertical));
  let fixedHi = fixedLo + i32(select(params.src.w, params.src.z, vertical));
  var acc = vec3f(0.0);
  if (m - r >= 0 && m + r < n && m - r >= srcLo && m + r < srcHi && fixedPos >= fixedLo && fixedPos < fixedHi) {
    let sx0 = u32(select(m - r, p.x, vertical) - i32(params.src.x));
    let sy0 = u32(select(p.y, m - r, vertical) - i32(params.src.y));
    var idx = sy0 * params.src.z + sx0;
    let step = select(1u, params.src.z, vertical);
    let tapsN = 2 * r;
    for (var t = 0; t <= tapsN; t++) {
      acc = fma3(tables[kerAt + u32(t)], read3(idx), acc);
      idx += step;
    }
  } else {
    for (var t = 0; t <= 2 * r; t++) {
      let k = mirror(m + t - r, n);
      let sx = select(k, p.x, vertical);
      let sy = select(p.y, k, vertical);
      let v = read3(inside(params.src, sx, sy));
      acc = fma3(tables[kerAt + u32(t)], v, acc);
    }
  }
  let base = params.aux.y + 3u * (id.y * params.dst.z + id.x);
  if ((params.flags & addFlag) != 0u) {
    let amp = bitcast<f32>(params.aux.w);
    if ((params.flags & accumulateFlag) != 0u) {
      dst3[base] = add(dst3[base], mul(amp, acc.x));
      dst3[base + 1u] = add(dst3[base + 1u], mul(amp, acc.y));
      dst3[base + 2u] = add(dst3[base + 2u], mul(amp, acc.z));
    } else {
      dst3[base] = mul(amp, acc.x);
      dst3[base + 1u] = mul(amp, acc.y);
      dst3[base + 2u] = mul(amp, acc.z);
    }
    return;
  }
  dst3[base] = acc.x;
  dst3[base + 1u] = acc.y;
  dst3[base + 2u] = acc.z;
}

var<workgroup> blur3Tile: array<f32, 3072>;
var<workgroup> blur3Ker: array<f32, 49>;

fn writeBlur3(id: vec3u, acc: vec3f) {
  let base = params.aux.y + 3u * (id.y * params.dst.z + id.x);
  if ((params.flags & addFlag) != 0u) {
    let amp = bitcast<f32>(params.aux.w);
    if ((params.flags & accumulateFlag) != 0u) {
      dst3[base] = add(dst3[base], mul(amp, acc.x));
      dst3[base + 1u] = add(dst3[base + 1u], mul(amp, acc.y));
      dst3[base + 2u] = add(dst3[base + 2u], mul(amp, acc.z));
    } else {
      dst3[base] = mul(amp, acc.x);
      dst3[base + 1u] = mul(amp, acc.y);
      dst3[base + 2u] = mul(amp, acc.z);
    }
    return;
  }
  dst3[base] = acc.x;
  dst3[base + 1u] = acc.y;
  dst3[base + 2u] = acc.z;
}

@compute @workgroup_size(16, 16)
fn darkroomBlur3TiledH(
  @builtin(global_invocation_id) id: vec3u,
  @builtin(local_invocation_id) lid: vec3u,
  @builtin(workgroup_id) wg: vec3u,
) {
  let r = i32(params.radius);
  let tapsN = 2 * r;
  let tid = lid.y * 16u + lid.x;
  if (tid <= u32(tapsN)) {
    blur3Ker[tid] = tables[params.aux.z + tid];
  }
  let tileW = u32(16 + 2 * r);
  let baseX = i32(params.dst.x + wg.x * 16u);
  let baseY = i32(params.dst.y + wg.y * 16u);
  let frameW = i32(params.bounds.x);
  let total = tileW * 16u;
  for (var idx = tid; idx < total; idx += 256u) {
    let cx = idx % tileW;
    let cy = idx / tileW;
    let kx = mirror(baseX - r + i32(cx), frameW);
    let v = read3(inside(params.src, kx, baseY + i32(cy)));
    let off = 3u * idx;
    blur3Tile[off] = v.x;
    blur3Tile[off + 1u] = v.y;
    blur3Tile[off + 2u] = v.z;
  }
  workgroupBarrier();
  if (outside(id)) {
    return;
  }
  var acc = vec3f(0.0);
  var off = 3u * (lid.y * tileW + lid.x);
  for (var t = 0; t <= tapsN; t++) {
    let v = vec3f(blur3Tile[off], blur3Tile[off + 1u], blur3Tile[off + 2u]);
    acc = fma3(blur3Ker[u32(t)], v, acc);
    off += 3u;
  }
  writeBlur3(id, acc);
}

@compute @workgroup_size(16, 16)
fn darkroomBlur3TiledV(
  @builtin(global_invocation_id) id: vec3u,
  @builtin(local_invocation_id) lid: vec3u,
  @builtin(workgroup_id) wg: vec3u,
) {
  let r = i32(params.radius);
  let tapsN = 2 * r;
  let tid = lid.y * 16u + lid.x;
  if (tid <= u32(tapsN)) {
    blur3Ker[tid] = tables[params.aux.z + tid];
  }
  let tileH = u32(16 + 2 * r);
  let baseX = i32(params.dst.x + wg.x * 16u);
  let baseY = i32(params.dst.y + wg.y * 16u);
  let frameH = i32(params.bounds.y);
  let total = 16u * tileH;
  for (var idx = tid; idx < total; idx += 256u) {
    let cx = idx & 15u;
    let cy = idx >> 4u;
    let ky = mirror(baseY - r + i32(cy), frameH);
    let v = read3(inside(params.src, baseX + i32(cx), ky));
    let off = 3u * idx;
    blur3Tile[off] = v.x;
    blur3Tile[off + 1u] = v.y;
    blur3Tile[off + 2u] = v.z;
  }
  workgroupBarrier();
  if (outside(id)) {
    return;
  }
  var acc = vec3f(0.0);
  var off = 3u * (lid.y * 16u + lid.x);
  for (var t = 0; t <= tapsN; t++) {
    let v = vec3f(blur3Tile[off], blur3Tile[off + 1u], blur3Tile[off + 2u]);
    acc = fma3(blur3Ker[u32(t)], v, acc);
    off += 48u;
  }
  writeBlur3(id, acc);
}

fn physBloomSample(p: vec2i) -> vec3f {
  let bw = bitcast<u32>(phys[137u]);
  let bh = bitcast<u32>(phys[138u]);
  if (bw == 0u || bh == 0u) {
    return vec3f(0.0);
  }
  let u = mul(add(f32(p.x), 0.5), phys[176u]);
  let v = mul(add(f32(p.y), 0.5), phys[177u]);
  let fx = clamp(sub(mul(u, f32(bw)), 0.5), 0.0, f32(bw - 1u));
  let fy = clamp(sub(mul(v, f32(bh)), 0.5), 0.0, f32(bh - 1u));
  let ix = min(u32(floor(fx)), bw - 2u);
  let iy = min(u32(floor(fy)), bh - 2u);
  let tx = sub(fx, f32(ix));
  let ty = sub(fy, f32(iy));
  let oneTx = sub(1.0, tx);
  let oneTy = sub(1.0, ty);
  let i00 = 3u * (iy * bw + ix);
  let i10 = i00 + 3u;
  let i01 = 3u * ((iy + 1u) * bw + ix);
  let i11 = i01 + 3u;
  var out = vec3f(0.0);
  for (var c = 0u; c < 3u; c++) {
    let p00 = bitcast<f32>(taps[i00 + c]);
    let p10 = bitcast<f32>(taps[i10 + c]);
    let p01 = bitcast<f32>(taps[i01 + c]);
    let p11 = bitcast<f32>(taps[i11 + c]);
    let lo = add(mul(p00, oneTx), mul(p10, tx));
    let hi = add(mul(p01, oneTx), mul(p11, tx));
    out[c] = add(mul(lo, oneTy), mul(hi, ty));
  }
  return out;
}

fn lensImage(p: vec2i, idx: u32, stride: u32) -> vec3f {
  let dx = sub(f32(p.x), phys[128u]);
  let dy = sub(f32(p.y), phys[129u]);
  let r2 = mul(add(mul(dx, dx), mul(dy, dy)), phys[131u]);
  let r = physSqrt(r2);
  let tSoft = clamp(mul(sub(r, darkOpticsSoftLo), darkOpticsInvSoftSpan), 0.0, 1.0);
  let softW = mul(mul(tSoft, tSoft), sub(3.0, mul(2.0, tSoft)));
  let cos2 = div(1.0, add(1.0, mul(r2, phys[135u])));
  let falloff = mul(cos2, cos2);
  let base = read3(inside(params.src, p.x, p.y));
  let soft = readOptBlur(3u * idx);
  let halo = readOptBlur(3u * (stride + idx));
  let softened = lerp3(base, soft, softW);
  let glowed = lerp3(softened, halo, phys[136u]);
  let direct = vec3f(mul(glowed.x, falloff), mul(glowed.y, falloff), mul(glowed.z, falloff));
  let glare = physBloomSample(p);
  return max(lerp3(direct, glare, phys[139u]), vec3f(0.0));
}

@compute @workgroup_size(16, 16)
fn darkroomOpticsCompose(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let idx = id.y * params.dst.z + id.x;
  write3(idx, lensImage(place(id), idx, params.dst.z * params.dst.w));
}

fn physDepthSceneSample(u: f32, v: f32) -> vec4f {
  let dw = bitcast<u32>(phys[170u]);
  let dh = bitcast<u32>(phys[171u]);
  let fx = clamp(mul(u, f32(dw - 1u)), 0.0, f32(dw - 1u));
  let fy = clamp(mul(v, f32(dh - 1u)), 0.0, f32(dh - 1u));
  let ix = min(u32(floor(fx)), dw - 2u);
  let iy = min(u32(floor(fy)), dh - 2u);
  let tx = sub(fx, f32(ix));
  let ty = sub(fy, f32(iy));
  let oneTx = sub(1.0, tx);
  let oneTy = sub(1.0, ty);
  let i00 = iy * dw + ix;
  let i10 = i00 + 1u;
  let i01 = (iy + 1u) * dw + ix;
  let i11 = i01 + 1u;
  let p00 = luts[i00];
  let p10 = luts[i10];
  let p01 = luts[i01];
  let p11 = luts[i11];
  var out = vec4f(0.0);
  for (var c = 0u; c < 4u; c++) {
    let lo = add(mul(p00[c], oneTx), mul(p10[c], tx));
    let hi = add(mul(p01[c], oneTx), mul(p11[c], tx));
    out[c] = add(mul(lo, oneTy), mul(hi, ty));
  }
  return out;
}

@compute @workgroup_size(16, 16)
fn darkroomDepthScene(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let sy = (params.dst.y + id.y) - params.src.y;
  let sx = (params.dst.x + id.x) - params.src.x;
  let srcIdx = sy * params.src.z + sx;
  let dstIdx = id.y * params.dst.z + id.x;
  let u = mul(f32(params.dst.x + id.x), phys[132u]);
  let v = mul(f32(params.dst.y + id.y), phys[133u]);
  let lin = max(read3(srcIdx), vec3f(0.0));
  let y = add(add(mul(darkDepthLumaR, lin.x), mul(darkDepthLumaG, lin.y)), mul(darkDepthLumaB, lin.z));
  let m = physDepthSceneSample(u, v);
  let strength = phys[172u];
  let inShadow = div(1.0, add(1.0, mul(y, 4.0)));
  let ext = mul(mul(darkDepthExt, m.y), sub(1.0, inShadow));
  let tone = mul(strength, add(m.x, ext));
  let scatter = mul(strength, add(mul(mul(darkDepthScat, m.y), add(darkDepthShadLo, mul(darkDepthShadHi, inShadow))), m.z));
  let wb = vec3f(add(1.0, tone), add(1.0, mul(darkDepthWbG, tone)), sub(1.0, mul(darkDepthWbB, tone)));
  var rgb = vec3f(mul(lin.x, wb.x), mul(lin.y, wb.y), mul(lin.z, wb.z));
  for (var c = 0u; c < 3u; c++) {
    rgb[c] = add(rgb[c], mul(scatter, sub(mul(phys[173u + c], y), rgb[c])));
  }
  let outY = max(add(add(mul(darkDepthLumaR, rgb.x), mul(darkDepthLumaG, rgb.y)), mul(darkDepthLumaB, rgb.z)), darkDepthMinY);
  let scale = mul(div(y, outY), fastExp2(mul(strength, m.w)));
  write3(dstIdx, max(vec3f(mul(rgb.x, scale), mul(rgb.y, scale), mul(rgb.z, scale)), vec3f(0.0)));
}

fn readOptBlur(at: u32) -> vec3f {
  let q = at >> 1u;
  let a = src2[q];
  let b = src2[q + 1u];
  if ((at & 1u) == 0u) {
    return vec3f(a.x, a.y, b.x);
  }
  return vec3f(a.y, b.x, b.y);
}

@compute @workgroup_size(16, 16)
fn darkroomExpose(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let dstIdx = id.y * params.dst.z + id.x;
  let stride = params.dst.z * params.dst.w;
  let flags = bitcast<u32>(phys[106u]);
  let sensN = (flags >> 4u) & 15u;

  var rgb: vec3f;
  if ((params.flags & darkOpticsFuseFlag) != 0u) {
    rgb = lensImage(place(id), dstIdx, stride);
  } else {
    let sy = (params.dst.y + id.y) - params.src.y;
    let sx = (params.dst.x + id.x) - params.src.x;
    let srcIdx = sy * params.src.z + sx;
    rgb = read3(srcIdx);
  }
  if (bitcast<u32>(phys[170u]) > 0u) {
    let u = mul(f32(params.dst.x + id.x), phys[132u]);
    let v = mul(f32(params.dst.y + id.y), phys[133u]);
    let lin = max(rgb, vec3f(0.0));
    let y = add(add(mul(darkDepthLumaR, lin.x), mul(darkDepthLumaG, lin.y)), mul(darkDepthLumaB, lin.z));
    let m = physDepthSceneSample(u, v);
    let strength = phys[172u];
    let inShadow = div(1.0, add(1.0, mul(y, 4.0)));
    let ext = mul(mul(darkDepthExt, m.y), sub(1.0, inShadow));
    let tone = mul(strength, add(m.x, ext));
    let scatter = mul(strength, add(mul(mul(darkDepthScat, m.y), add(darkDepthShadLo, mul(darkDepthShadHi, inShadow))), m.z));
    let wb = vec3f(add(1.0, tone), add(1.0, mul(darkDepthWbG, tone)), sub(1.0, mul(darkDepthWbB, tone)));
    var drgb = vec3f(mul(lin.x, wb.x), mul(lin.y, wb.y), mul(lin.z, wb.z));
    for (var c = 0u; c < 3u; c++) {
      drgb[c] = add(drgb[c], mul(scatter, sub(mul(phys[173u + c], y), drgb[c])));
    }
    let outY = max(add(add(mul(darkDepthLumaR, drgb.x), mul(darkDepthLumaG, drgb.y)), mul(darkDepthLumaB, drgb.z)), darkDepthMinY);
    let dscale = mul(div(y, outY), fastExp2(mul(strength, m.w)));
    rgb = max(vec3f(mul(drgb.x, dscale), mul(drgb.y, dscale), mul(drgb.z, dscale)), vec3f(0.0));
  } else if ((params.flags & darkClampZeroFlag) != 0u) {
    rgb = max(rgb, vec3f(0.0));
  }
  let exposure = layerExposures(rgb, sensN);
  for (var k = 0u; k < sensN; k++) {
    dst1[k * stride + dstIdx] = exposure[k];
  }
}

fn layerExposures(rgb: vec3f, sensN: u32) -> vec4f {
  var exposure = vec4f(0.0);
  let xyz = physMat3(0u, rgb);
  let total = add(add(xyz.x, xyz.y), xyz.z);
  var cx = phys[103u];
  var cy = phys[104u];
  var scale = 0.0;
  if (total > darkest) {
    cx = div(xyz.x, total);
    cy = div(xyz.y, total);
    scale = total;
  }
  let fx = clamp(mul(cx, darkExpInvX), 0.0, 112.0);
  let fy = clamp(mul(cy, darkExpInvY), 0.0, 126.0);
  let ix = min(u32(floor(fx)), 111u);
  let iy = min(u32(floor(fy)), 125u);
  let tx = sub(fx, f32(ix));
  let ty = sub(fy, f32(iy));
  let oneMinusTx = sub(1.0, tx);
  let oneMinusTy = sub(1.0, ty);
  let strideX = 127u * sensN;
  let p00 = ix * strideX + iy * sensN;
  let p01 = p00 + sensN;
  let p10 = p00 + strideX;
  let p11 = p10 + sensN;
  let evGain = phys[45u];
  for (var k = 0u; k < sensN; k++) {
    let low = add(mul(src1[p00 + k], oneMinusTy), mul(src1[p01 + k], ty));
    let high = add(mul(src1[p10 + k], oneMinusTy), mul(src1[p11 + k], ty));
    let raw = mul(add(mul(low, oneMinusTx), mul(high, tx)), scale);
    exposure[k] = max(mul(raw, evGain), darkMinExp);
  }
  return exposure;
}

@compute @workgroup_size(16, 16)
fn darkroomBlur1(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let vertical = (params.flags & verticalFlag) != 0u;
  let m = select(p.x, p.y, vertical);
  let n = i32(select(params.bounds.x, params.bounds.y, vertical));
  let r = i32(params.radius);
  var acc = 0.0;
  for (var t = 0; t <= 2 * r; t++) {
    let k = mirror(m + t - r, n);
    let sx = select(k, p.x, vertical);
    let sy = select(p.y, k, vertical);
    let v = src1[params.aux.x + inside(params.src, sx, sy)];
    acc = fma(tables[params.aux.z + u32(t)], v, acc);
  }
  let outAt = params.aux.y + id.y * params.dst.z + id.x;
  if ((params.flags & addFlag) == 0u) {
    dst1[outAt] = acc;
    return;
  }
  let amp = bitcast<f32>(params.aux.w);
  var outVal = mul(amp, acc);
  if ((params.flags & accumulateFlag) != 0u) {
    outVal = fma(amp, acc, dst1[outAt]);
  }
  if ((params.flags & darkClampZeroFlag) != 0u) {
    outVal = max(outVal, 0.0);
  }
  dst1[outAt] = outVal;
}

var<workgroup> mtfSrc: array<f32, 2304>;
var<workgroup> mtfHoriz: array<f32, 768>;
var<workgroup> mtfKer: array<f32, 33>;

@compute @workgroup_size(16, 16)
fn darkroomMtfTiled(
  @builtin(global_invocation_id) id: vec3u,
  @builtin(local_invocation_id) lid: vec3u,
  @builtin(workgroup_id) wg: vec3u,
) {
  let r = i32(params.radius);
  let tileW = u32(16 + 2 * r);
  let tileH = u32(16 + 2 * r);
  let baseX = i32(params.dst.x + wg.x * 16u);
  let baseY = i32(params.dst.y + wg.y * 16u);
  let srcOff = params.aux.x;
  let tid = lid.y * 16u + lid.x;
  let total = tileW * tileH;
  for (var idx = tid; idx < total; idx += 256u) {
    let cx = idx % tileW;
    let cy = idx / tileW;
    let gx = baseX - r + i32(cx);
    let gy = baseY - r + i32(cy);
    mtfSrc[cy * 48u + cx] = src1[srcOff + inside(params.src, gx, gy)];
  }
  workgroupBarrier();

  let frameW = i32(params.bounds.x);
  let frameH = i32(params.bounds.y);
  let midY0 = max(0, i32(params.dst.y) - r);
  let midY1 = min(frameH, i32(params.dst.y + params.dst.w) + r) - 1;
  let kerAt = params.aux.z;
  let tapsN = 2 * r;
  let px = baseX + i32(lid.x);
  let xValid = wg.x * 16u + lid.x < params.dst.z;
  let interiorX = baseX - r >= 0 && baseX + 15 + r < frameW;
  if (xValid) {
    if (interiorX) {
      for (var cy = lid.y; cy < tileH; cy += 16u) {
        let tileY = baseY - r + i32(cy);
        if (tileY >= midY0 && tileY <= midY1) {
          var acc = 0.0;
          let rowBase = cy * 48u + lid.x;
          for (var t = 0; t <= tapsN; t++) {
            acc = fma(tables[kerAt + u32(t)], mtfSrc[rowBase + u32(t)], acc);
          }
          mtfHoriz[cy * 16u + lid.x] = acc;
        }
      }
    } else {
      for (var cy = lid.y; cy < tileH; cy += 16u) {
        let tileY = baseY - r + i32(cy);
        if (tileY >= midY0 && tileY <= midY1) {
          var acc = 0.0;
          let rowBase = cy * 48u;
          for (var t = 0; t <= tapsN; t++) {
            let kx = mirror(px + t - r, frameW);
            let sx = u32(kx - (baseX - r));
            acc = fma(tables[kerAt + u32(t)], mtfSrc[rowBase + sx], acc);
          }
          mtfHoriz[cy * 16u + lid.x] = acc;
        }
      }
    }
  }
  workgroupBarrier();

  if (outside(id)) {
    return;
  }
  let py = baseY + i32(lid.y);
  let interiorY = baseY - r >= midY0 && baseY + 15 + r <= midY1;
  var acc = 0.0;
  if (interiorY) {
    var colIdx = lid.y * 16u + lid.x;
    for (var t = 0; t <= tapsN; t++) {
      acc = fma(tables[kerAt + u32(t)], mtfHoriz[colIdx], acc);
      colIdx += 16u;
    }
  } else {
    for (var t = 0; t <= tapsN; t++) {
      let ky = clamp(mirror(py + t - r, frameH), midY0, midY1);
      let sy = u32(ky - (baseY - r));
      acc = fma(tables[kerAt + u32(t)], mtfHoriz[sy * 16u + lid.x], acc);
    }
  }
  let outAt = params.aux.y + id.y * params.dst.z + id.x;
  let amp = bitcast<f32>(params.aux.w);
  var outVal = mul(amp, acc);
  if ((params.flags & accumulateFlag) != 0u) {
    outVal = fma(amp, acc, dst1[outAt]);
  }
  if ((params.flags & darkClampZeroFlag) != 0u) {
    outVal = max(outVal, 0.0);
  }
  dst1[outAt] = outVal;
}

@compute @workgroup_size(16, 16)
fn darkroomMtfTiled4(
  @builtin(global_invocation_id) id: vec3u,
  @builtin(local_invocation_id) lid: vec3u,
  @builtin(workgroup_id) wg: vec3u,
) {
  let maxR = i32(params.radius);
  let tileW = u32(16 + 2 * maxR);
  let tileH = u32(16 + 2 * maxR);
  let baseX = i32(params.dst.x + wg.x * 16u);
  let baseY = i32(params.dst.y + wg.y * 16u);
  let srcOff = params.aux.x;
  let tid = lid.y * 16u + lid.x;
  let total = tileW * tileH;
  for (var idx = tid; idx < total; idx += 256u) {
    let cx = idx % tileW;
    let cy = idx / tileW;
    let gx = baseX - maxR + i32(cx);
    let gy = baseY - maxR + i32(cy);
    mtfSrc[cy * 48u + cx] = src1[srcOff + inside(params.src, gx, gy)];
  }
  workgroupBarrier();

  let frameW = i32(params.bounds.x);
  let frameH = i32(params.bounds.y);
  let px = baseX + i32(lid.x);
  let py = baseY + i32(lid.y);
  let xValid = wg.x * 16u + lid.x < params.dst.z;
  let inDst = !outside(id);
  var outVal = 0.0;

  for (var g = 0u; g < 4u; g++) {
    let rg = i32((params.count >> (g * 8u)) & 0xffu);
    let kerAt = params.taps[g];
    let tapsN = 2 * rg;
    if (tid <= u32(tapsN)) {
      mtfKer[tid] = tables[kerAt + tid];
    }
    workgroupBarrier();

    let pad = u32(maxR - rg);
    let tileHg = u32(16 + 2 * rg);
    let midY0 = max(0, i32(params.dst.y) - rg);
    let midY1 = min(frameH, i32(params.dst.y + params.dst.w) + rg) - 1;
    let interiorX = baseX - rg >= 0 && baseX + 15 + rg < frameW;
    if (xValid) {
      if (interiorX) {
        for (var cy = lid.y; cy < tileHg; cy += 16u) {
          let tileY = baseY - rg + i32(cy);
          if (tileY >= midY0 && tileY <= midY1) {
            var acc = 0.0;
            let rowBase = (cy + pad) * 48u + pad + lid.x;
            for (var t = 0; t <= tapsN; t++) {
              acc = fma(mtfKer[u32(t)], mtfSrc[rowBase + u32(t)], acc);
            }
            mtfHoriz[cy * 16u + lid.x] = acc;
          }
        }
      } else {
        for (var cy = lid.y; cy < tileHg; cy += 16u) {
          let tileY = baseY - rg + i32(cy);
          if (tileY >= midY0 && tileY <= midY1) {
            var acc = 0.0;
            let rowBase = (cy + pad) * 48u;
            for (var t = 0; t <= tapsN; t++) {
              let kx = mirror(px + t - rg, frameW);
              let sx = u32(kx - (baseX - maxR));
              acc = fma(mtfKer[u32(t)], mtfSrc[rowBase + sx], acc);
            }
            mtfHoriz[cy * 16u + lid.x] = acc;
          }
        }
      }
    }
    workgroupBarrier();

    if (inDst) {
      let interiorY = baseY - rg >= midY0 && baseY + 15 + rg <= midY1;
      var acc = 0.0;
      if (interiorY) {
        var colIdx = lid.y * 16u + lid.x;
        for (var t = 0; t <= tapsN; t++) {
          acc = fma(mtfKer[u32(t)], mtfHoriz[colIdx], acc);
          colIdx += 16u;
        }
      } else {
        for (var t = 0; t <= tapsN; t++) {
          let ky = clamp(mirror(py + t - rg, frameH), midY0, midY1);
          let sy = u32(ky - (baseY - rg));
          acc = fma(mtfKer[u32(t)], mtfHoriz[sy * 16u + lid.x], acc);
        }
      }
      let amp = params.slope[g];
      if (g == 0u) {
        outVal = mul(amp, acc);
      } else {
        outVal = fma(amp, acc, outVal);
      }
    }
    if (g < 3u) {
      workgroupBarrier();
    }
  }

  if (inDst) {
    let outAt = params.aux.y + id.y * params.dst.z + id.x;
    dst1[outAt] = max(outVal, 0.0);
  }
}

@compute @workgroup_size(16, 16)
fn darkroomAccum1(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let v = src1[inside(params.src, p.x, p.y)];
  var base = 0.0;
  if ((params.flags & accumulateFlag) != 0u) {
    base = bitcast<f32>(taps[inside(params.taps, p.x, p.y)]);
  }
  let w = bitcast<f32>(params.aux.w);
  dst1[id.y * params.dst.z + id.x] = fma(w, v, base);
}

@compute @workgroup_size(16, 16)
fn darkroomHalationSource(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let idx = id.y * params.dst.z + id.x;
  let stride = params.dst.z * params.dst.w;
  let flags = bitcast<u32>(phys[106u]);
  let sensN = (flags >> 4u) & 15u;
  var reach = 0.0;
  if (sensN == 1u) {
    reach = mul(src1[idx], phys[150u]);
  } else {
    let r = mul(src1[idx], phys[150u]);
    let g = mul(src1[stride + idx], phys[151u]);
    let b = mul(src1[2u * stride + idx], phys[152u]);
    reach = add(add(mul(darkHalReachR, r), mul(darkHalReachG, g)), mul(darkHalReachB, b));
  }
  dst1[idx] = reach;
}

fn halationGlow(p: vec2i) -> f32 {
  if (params.count == 0u) {
    return 0.0;
  }
  return bitcast<f32>(taps[inside(params.taps, p.x, p.y)]);
}

fn halationExposed(c: u32, e: f32, glow: f32) -> f32 {
  var outVal = max(e, darkMinExp);
  if (params.count != 0u && c < 3u) {
    let back = phys[140u + c];
    if (back > 0.0) {
      let bal = mul(e, phys[150u + c]);
      outVal = max(mul(mul(add(bal, mul(back, glow)), phys[143u + c]), phys[146u + c]), darkMinExp);
    }
  }
  return outVal;
}

fn firstPlaneOf(j: u32, exposed: f32) -> f32 {
  let imgN = (bitcast<u32>(phys[106u]) >> 8u) & 15u;
  let curveK = select(min(1u, imgN - 1u), j, j < imgN);
  let le = physLog10(mul(exposed, phys[105u]));
  return negativeDensity(curveK, sub(le, phys[67u + j]));
}

@compute @workgroup_size(16, 16)
fn darkroomHalationApply(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let srcIdx = inside(params.src, p.x, p.y);
  let srcStride = params.src.z * params.src.w;
  let dstIdx = id.y * params.dst.z + id.x;
  let dstStride = params.dst.z * params.dst.w;
  let sensN = (bitcast<u32>(phys[106u]) >> 4u) & 15u;
  let glow = halationGlow(p);
  for (var c = 0u; c < sensN; c++) {
    dst1[c * dstStride + dstIdx] = halationExposed(c, src1[c * srcStride + srcIdx], glow);
  }
}

@compute @workgroup_size(16, 16)
fn darkroomHalationFirstPlane4(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let srcIdx = inside(params.src, p.x, p.y);
  let srcStride = params.src.z * params.src.w;
  let dstIdx = id.y * params.dst.z + id.x;
  let dstStride = params.dst.z * params.dst.w;
  let sensN = (bitcast<u32>(phys[106u]) >> 4u) & 15u;
  let glow = halationGlow(p);
  var first = vec4f(0.0);
  for (var c = 0u; c < sensN; c++) {
    let exposed = halationExposed(c, src1[c * srcStride + srcIdx], glow);
    dst1[c * dstStride + dstIdx] = exposed;
    first[c] = firstPlaneOf(c, exposed);
  }
  write4(dstIdx, first);
}

@compute @workgroup_size(16, 16)
fn darkroomFirstPlane(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let idx = id.y * params.dst.z + id.x;
  let stride = params.dst.z * params.dst.w;
  let j = params.count;
  dst1[idx] = firstPlaneOf(j, src1[j * stride + idx]);
}

@compute @workgroup_size(16, 16)
fn darkroomDirBlend(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let core = src1[inside(params.src, p.x, p.y)];
  let tail = bitcast<f32>(taps[inside(params.taps, p.x, p.y)]);
  dst1[params.aux.y + id.y * params.dst.z + id.x] = add(mul(phys[157u], core), mul(phys[158u], tail));
}

fn write4(idx: u32, v: vec4f) {
  let at = 2u * idx;
  dst2[at] = v.xy;
  dst2[at + 1u] = v.zw;
}

fn read4Src2(idx: u32) -> vec4f {
  let at = 2u * idx;
  return vec4f(src2[at], src2[at + 1u]);
}


@compute @workgroup_size(16, 16)
fn pyramidReduce4(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let m = axisOf(p);
  let n = lengthOf();
  let s = i32(params.count);
  let r = i32(params.radius);
  var acc = vec4f(0.0);
  for (var t = 0; t <= 2 * r; t++) {
    let w = tables[params.aux.z + u32(t)];
    let v = luts[along(p, mirror(s * m + t - r, n))];
    acc = vec4f(fma(w, v.x, acc.x), fma(w, v.y, acc.y), fma(w, v.z, acc.z), fma(w, v.w, acc.w));
  }
  write4(id.y * params.dst.z + id.x, acc);
}

struct Axis4 {
  src: vec4u,
  n: i32,
  vertical: bool,
  at: u32,
  radius: i32,
  scale: i32,
  pairs: bool,
}

fn paramsAxis4() -> Axis4 {
  return Axis4(params.src, lengthOf(), (params.flags & verticalFlag) != 0u, params.aux.z, i32(params.radius), i32(params.count), false);
}

fn coreAxis4() -> Axis4 {
  let shape = bitcast<vec4u>(params.awg[1]);
  return Axis4(bitcast<vec4u>(params.awg[0]), i32(shape.x), true, shape.y, i32(shape.z), i32(shape.w), true);
}

fn axisTap4(a: Axis4, p: vec2i, k: i32) -> vec4f {
  var i = inside(a.src, k, p.y);
  if (a.vertical) {
    i = inside(a.src, p.x, k);
  }
  if (a.pairs) {
    return read4Src2(i);
  }
  return luts[i];
}

fn blurAlong4(a: Axis4, p: vec2i) -> vec4f {
  let m = select(p.x, p.y, a.vertical);
  var acc = vec4f(0.0);
  for (var t = 0; t <= 2 * a.radius; t++) {
    let w = tables[a.at + u32(t)];
    let v = axisTap4(a, p, mirror(m + t - a.radius, a.n));
    acc = vec4f(fma(w, v.x, acc.x), fma(w, v.y, acc.y), fma(w, v.z, acc.z), fma(w, v.w, acc.w));
  }
  return acc;
}

fn expandAlong4(a: Axis4, p: vec2i) -> vec4f {
  let q = select(p.x, p.y, a.vertical);
  let m0 = q / a.scale;
  let phase = u32(q - m0 * a.scale);
  var acc = vec4f(0.0);
  for (var k = 0; k < 4; k++) {
    let w = tables[a.at + 4u * phase + u32(k)];
    let v = axisTap4(a, p, mirror(m0 + k - 1, a.n));
    acc = vec4f(fma(w, v.x, acc.x), fma(w, v.y, acc.y), fma(w, v.z, acc.z), fma(w, v.w, acc.w));
  }
  return acc;
}

fn clampInto(r: vec4u, p: vec2i) -> vec2i {
  return vec2i(clamp(p.x, i32(r.x), i32(r.x + r.z) - 1), clamp(p.y, i32(r.y), i32(r.y + r.w) - 1));
}

fn dirCore4(p: vec2i) -> vec4f {
  let grid = bitcast<vec4u>(params.slope);
  if ((params.flags & darkCoreExpandFlag) != 0u) {
    return expandAlong4(coreAxis4(), clampInto(grid, p));
  }
  if ((params.flags & darkCoreBlurFlag) != 0u) {
    return blurAlong4(coreAxis4(), clampInto(grid, p));
  }
  return read4Src2(inside(grid, p.x, p.y));
}

@compute @workgroup_size(16, 16)
fn pyramidBlur4(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  write4(id.y * params.dst.z + id.x, blurAlong4(paramsAxis4(), place(id)));
}

@compute @workgroup_size(16, 16)
fn pyramidExpand4(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  write4(id.y * params.dst.z + id.x, expandAlong4(paramsAxis4(), place(id)));
}

const darkBlendDirFlag = 8192u;
const darkGrainFlag = 16384u;
const darkKeepPreFlag = 32768u;
const darkTailExpandFlag = 65536u;
const darkTailBlurFlag = 131072u;
const darkCoreExpandFlag = 262144u;
const darkCoreBlurFlag = 524288u;

fn dirBlend4(core: vec4f, tail: vec4f) -> vec4f {
  let wc = phys[157u];
  let wt = phys[158u];
  return vec4f(
    add(mul(wc, core.x), mul(wt, tail.x)),
    add(mul(wc, core.y), mul(wt, tail.y)),
    add(mul(wc, core.z), mul(wt, tail.z)),
    add(mul(wc, core.w), mul(wt, tail.w)),
  );
}

fn negativeDensity(layer: u32, logE: f32) -> f32 {
  return physTable(bitcast<u32>(phys[107u + layer]), 8192u, darkNegMin, darkNegInvStep, logE);
}

fn interimageShift(layer: u32, first: f32, spread: vec4f, sensN: u32) -> f32 {
  let release = phys[83u + layer];
  let power = phys[86u];
  var shift = 0.0;
  for (var j = 0u; j < sensN; j++) {
    let coupling = phys[71u + 4u * layer + j];
    if (j != layer && coupling != 0.0) {
      let difference = sub(first, spread[j]);
      shift = add(shift, mul(coupling, add(difference, mul(release, physHypot(difference)))));
    }
  }
  if (power != 0.0 && shift != 0.0) {
    shift = mul(shift, physPow(div(max(first, darkMinFirst), phys[87u + layer]), power));
  }
  return shift;
}

fn finalDensity(layer: u32, logE: f32, shift: f32) -> f32 {
  let shifted = add(logE, mul(shift, phys[90u + layer]));
  return add(negativeDensity(layer, shifted), phys[46u]);
}

fn spatialDensity(dirIdx: u32, dirStride: u32, spread: vec4f) -> vec3f {
  let flags = bitcast<u32>(phys[106u]);
  let sensN = (flags >> 4u) & 15u;
  let imgN = (flags >> 8u) & 15u;
  var density = vec3f(0.0);
  for (var i = 0u; i < imgN; i++) {
    let logE = physLog10(mul(src1[i * dirStride + dirIdx], phys[105u]));
    let first = negativeDensity(i, sub(logE, phys[67u + i]));
    let between = interimageShift(i, first, spread, sensN);
    let shift = add(between, mul(phys[156u], sub(first, spread[i])));
    density[i] = finalDensity(i, logE, shift);
  }
  return select(density, vec3f(density.x), imgN == 1u);
}

fn physGrained(d: vec3f, sharedGrain: f32, layers: vec3f) -> vec3f {
  let imgN = (bitcast<u32>(phys[106u]) >> 8u) & 15u;
  let wShared = phys[160u];
  let wLayer = phys[161u];
  let envAt = bitcast<u32>(phys[168u]);

  if (imgN == 1u) {
    let fill = clamp(mul(sub(d.x, phys[46u]), phys[165u]), 0.0, 1.0);
    let env = physTable(envAt, 1024u, 0.0, 1024.0, fill);
    let v = max(add(d.x, mul(mul(phys[162u], env), mul(wShared, sharedGrain))), 0.0);
    return vec3f(v, v, v);
  }
  var res = vec3f(0.0);
  for (var c = 0u; c < 3u; c++) {
    var z = mul(wShared, sharedGrain);
    if (hasGrainLayers()) {
      z = add(z, mul(wLayer, layers[c]));
    }
    let fill = clamp(mul(sub(d[c], phys[46u]), phys[165u + c]), 0.0, 1.0);
    let env = physTable(envAt, 1024u, 0.0, 1024.0, fill);
    res[c] = max(add(d[c], mul(mul(phys[162u + c], env), z)), 0.0);
  }
  return res;
}

fn hasGrainLayers() -> bool {
  return bitcast<u32>(phys[169u]) != 0u;
}

fn layersFromTaps(idx: u32, stride: u32) -> vec3f {
  if (!hasGrainLayers()) {
    return vec3f(0.0);
  }
  return vec3f(bitcast<f32>(taps[stride + idx]), bitcast<f32>(taps[2u * stride + idx]), bitcast<f32>(taps[3u * stride + idx]));
}

fn finishSpatial(outIdx: u32, outStride: u32, density: vec3f) {
  if ((params.flags & darkKeepPreFlag) != 0u) {
    dst1[outIdx * 3u] = density.x;
    dst1[outIdx * 3u + 1u] = density.y;
    dst1[outIdx * 3u + 2u] = density.z;
  }
  if ((params.flags & darkGrainFlag) == 0u) {
    write3(outIdx, density);
    return;
  }
  write3(outIdx, physGrained(density, bitcast<f32>(taps[outIdx]), layersFromTaps(outIdx, outStride)));
}

@compute @workgroup_size(16, 16)
fn darkroomDevelopGrain4(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let dirIdx = inside(params.taps, p.x, p.y);
  let dirStride = params.taps.z * params.taps.w;
  let outIdx = id.y * params.dst.z + id.x;
  var spread = vec4f(0.0);
  if ((params.flags & darkBlendDirFlag) != 0u) {
    spread = dirBlend4(luts[inside(params.src, p.x, p.y)], read4Src2(dirIdx));
  } else if ((params.flags & darkTailExpandFlag) != 0u) {
    spread = dirBlend4(dirCore4(p), expandAlong4(paramsAxis4(), p));
  } else if ((params.flags & darkTailBlurFlag) != 0u) {
    spread = dirBlend4(dirCore4(p), blurAlong4(paramsAxis4(), p));
  } else {
    spread = luts[outIdx];
  }
  finishSpatial(outIdx, params.dst.z * params.dst.w, spatialDensity(dirIdx, dirStride, spread));
}

@compute @workgroup_size(16, 16)
fn darkroomDevelopGrain(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let p = place(id);
  let dirIdx = inside(params.src, p.x, p.y);
  let dirStride = params.src.z * params.src.w;
  let outIdx = id.y * params.dst.z + id.x;
  let outStride = params.dst.z * params.dst.w;
  let sensN = min((bitcast<u32>(phys[106u]) >> 4u) & 15u, 4u);
  var spread = vec4f(0.0);
  for (var j = 0u; j < sensN; j++) {
    spread[j] = src3[j * outStride + outIdx];
  }
  finishSpatial(outIdx, outStride, spatialDensity(dirIdx, dirStride, spread));
}

@compute @workgroup_size(16, 16)
fn darkroomGrainApply(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let idx = id.y * params.dst.z + id.x;
  let stride = params.dst.z * params.dst.w;
  var layers = vec3f(0.0);
  if (hasGrainLayers()) {
    layers = vec3f(src1[stride + idx], src1[2u * stride + idx], src1[3u * stride + idx]);
  }
  write3(idx, physGrained(read3(idx), src1[idx], layers));
}

@compute @workgroup_size(16, 16)
fn darkroomDevelop(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let sy = (params.dst.y + id.y) - params.src.y;
  let sx = (params.dst.x + id.x) - params.src.x;
  let srcIdx = sy * params.src.z + sx;
  let dstIdx = id.y * params.dst.z + id.x;

  let flags = bitcast<u32>(phys[106u]);
  let sensN = (flags >> 4u) & 15u;
  let imgN = (flags >> 8u) & 15u;

  let exposure = layerExposures(read3(srcIdx), sensN);
  var logE = vec4f(0.0);
  var first = vec4f(0.0);
  for (var k = 0u; k < sensN; k++) {
    logE[k] = physLog10(mul(exposure[k], phys[105u]));
    let curve = select(min(1u, imgN - 1u), k, k < imgN);
    first[k] = negativeDensity(curve, sub(logE[k], phys[67u + k]));
  }
  var density = vec3f(0.0);
  for (var i = 0u; i < imgN; i++) {
    let shift = interimageShift(i, first[i], first, sensN);
    density[i] = finalDensity(i, logE[i], shift);
  }
  write3(dstIdx, select(density, vec3f(density.x), imgN == 1u));
}

@compute @workgroup_size(256)
fn darkroomSamples(@builtin(global_invocation_id) id: vec3u) {
  let k = id.x;
  if (k >= params.count) {
    return;
  }
  let grid = params.aux.xy;
  let size = params.src.zw;
  let cell = vec2u(k % grid.x, k / grid.x);
  let hash = pcg(k);
  let jitter = vec2u(hash & 0xffffu, hash >> 16u);
  let offset = jitter * (size >> vec2u(16u)) + ((jitter * (size & vec2u(0xffffu))) >> vec2u(16u));
  let pixel = cell * (size / grid) + (cell * (size % grid) + offset) / grid;
  let density = read3(pixel.y * size.x + pixel.x);
  write3(k, physAboutGrey(density));
}

fn physToneDensity(record: vec3f, kind: u32) -> vec3f {
  let first = physTable(bitcast<u32>(phys[110u]), 8192u, darkToneMin, darkToneInvStep, record.x);
  if (kind == 2u) {
    return vec3f(first);
  }
  return vec3f(
    first,
    physTable(bitcast<u32>(phys[111u]), 8192u, darkToneMin, darkToneInvStep, record.y),
    physTable(bitcast<u32>(phys[112u]), 8192u, darkToneMin, darkToneInvStep, record.z),
  );
}

fn physEvalScannerSrgb(record: vec3f) -> vec3f {
  let flags = bitcast<u32>(phys[106u]);
  let kind = flags & 3u;
  let d = physToneDensity(record, kind);
  let white = phys[50u];
  let glare = phys[51u];
  let oneMinusGlare = sub(1.0, glare);
  if (kind == 2u) {
    let p = physExp10(-d.x);
    let v = mul(white, add(mul(oneMinusGlare, p), glare));
    return vec3f(v, v, v);
  }
  var passed = vec3f(physExp10(-d.x), physExp10(-d.y), physExp10(-d.z));
  let dyeMix = phys[52u];
  if ((flags & 8u) != 0u && dyeMix > 0.0) {
    let inv = select(phys[98u], phys[99u], kind == 1u);
    let logRel = cube(params.print, vec3f(mul(max(d.x, 0.0), inv), mul(max(d.y, 0.0), inv), mul(max(d.z, 0.0), inv)));
    let dyedXyz = vec3f(
      mul(physExp10(logRel.x), phys[100u]),
      mul(physExp10(logRel.y), phys[101u]),
      mul(physExp10(logRel.z), phys[102u]),
    );
    let comp = physCompressSrgb(physMat3(9u, dyedXyz));
    let dyed = vec3f(max(comp.x, darkMinDyed), max(comp.y, darkMinDyed), max(comp.z, darkMinDyed));
    let a = sub(1.0, dyeMix);
    passed = vec3f(
      mul(physPow(passed.x, a), physPow(dyed.x, dyeMix)),
      mul(physPow(passed.y, a), physPow(dyed.y, dyeMix)),
      mul(physPow(passed.z, a), physPow(dyed.z, dyeMix)),
    );
  }
  return vec3f(
    mul(white, add(mul(oneMinusGlare, passed.x), glare)),
    mul(white, add(mul(oneMinusGlare, passed.y), glare)),
    mul(white, add(mul(oneMinusGlare, passed.z), glare)),
  );
}

fn physSilverRelXyz(d: f32) -> vec3f {
  let at = bitcast<u32>(phys[122u]);
  let t = clamp(mul(d, darkSilverInvStep), 0.0, 290.0);
  let i = min(u32(floor(t)), 289u);
  let frac = sub(t, f32(i));
  let lo = at + 3u * i;
  let hi = lo + 3u;
  return vec3f(
    physExp10(add(phys[lo], mul(sub(phys[hi], phys[lo]), frac))),
    physExp10(add(phys[lo + 1u], mul(sub(phys[hi + 1u], phys[lo + 1u]), frac))),
    physExp10(add(phys[lo + 2u], mul(sub(phys[hi + 2u], phys[lo + 2u]), frac))),
  );
}

fn physDepthPrintSample(u: f32, v: f32) -> vec2f {
  let dw = bitcast<u32>(phys[128u]);
  let dh = bitcast<u32>(phys[129u]);
  let fx = clamp(mul(u, f32(dw - 1u)), 0.0, f32(dw - 1u));
  let fy = clamp(mul(v, f32(dh - 1u)), 0.0, f32(dh - 1u));
  let ix = min(u32(floor(fx)), dw - 2u);
  let iy = min(u32(floor(fy)), dh - 2u);
  let tx = sub(fx, f32(ix));
  let ty = sub(fy, f32(iy));
  let oneTx = sub(1.0, tx);
  let oneTy = sub(1.0, ty);
  let i00 = iy * dw + ix;
  let i10 = i00 + 1u;
  let i01 = (iy + 1u) * dw + ix;
  let i11 = i01 + 1u;
  let p00 = src2[i00];
  let p10 = src2[i10];
  let p01 = src2[i01];
  let p11 = src2[i11];
  let loX = add(mul(p00.x, oneTx), mul(p10.x, tx));
  let hiX = add(mul(p01.x, oneTx), mul(p11.x, tx));
  let loY = add(mul(p00.y, oneTx), mul(p10.y, tx));
  let hiY = add(mul(p01.y, oneTx), mul(p11.y, tx));
  return vec2f(add(mul(loX, oneTy), mul(hiX, ty)), add(mul(loY, oneTy), mul(hiY, ty)));
}

fn physSrgbLut(base: u32, v: f32) -> f32 {
  let f = mul(clamp(v, 0.0, 1.0), 4096.0);
  let i = min(u32(f), 4095u);
  let t = sub(f, f32(i));
  let a = phys[base + i];
  let b = phys[base + i + 1u];
  return add(a, mul(sub(b, a), t));
}

fn physSlideDensity(graded: vec3f) -> vec3f {
  let dMin = phys[47u];
  return vec3f(
    add(clamp(add(graded.x, phys[61u]), 0.0, darkSlideMaxClamp), dMin),
    add(clamp(add(graded.y, phys[62u]), 0.0, darkSlideMaxClamp), dMin),
    add(clamp(add(graded.z, phys[63u]), 0.0, darkSlideMaxClamp), dMin),
  );
}

fn darkroomEvalFinish(id: vec3u) -> vec3f {
  let idx = id.y * params.dst.z + id.x;
  let density = read3(idx);
  let ag = physAboutGrey(density);
  var grade = phys[56u];
  var lighten = phys[60u];
  if (bitcast<u32>(phys[128u]) != 0u) {
    let u = mul(f32(params.dst.x + id.x), phys[132u]);
    let v = mul(f32(params.dst.y + id.y), phys[133u]);
    let pm = physDepthPrintSample(u, v);
    let strength = phys[130u];
    lighten = add(lighten, mul(mul(strength, pm.x), phys[131u]));
    grade = mul(grade, add(1.0, mul(strength, pm.y)));
  }
  let graded = vec3f(
    mul(sub(add(ag.x, phys[57u]), lighten), grade),
    mul(sub(add(ag.y, phys[58u]), lighten), grade),
    mul(sub(add(ag.z, phys[59u]), lighten), grade),
  );

  let flags = bitcast<u32>(phys[106u]);
  let kind = flags & 3u;
  let isScanner = (flags & 4u) != 0u;

  if (isScanner) {
    var input = graded;
    if (kind == 1u) {
      let sd = physSlideDensity(graded);
      let inv = phys[99u];
      let light = cube(params.negative, vec3f(mul(sd.x, inv), mul(sd.y, inv), mul(sd.z, inv)));
      let rec = physScanRecord(light);
      input = vec3f(sub(rec.x, phys[64u]), sub(rec.y, phys[65u]), sub(rec.z, phys[66u]));
    }
    let srgb = clamp(physEvalScannerSrgb(input), vec3f(0.0), vec3f(1.0));
    return physMat3(27u, srgb);
  }

  if (kind == 1u) {
    let sd = physSlideDensity(graded);
    let inv = phys[99u];
    let logRel = cube(params.print, vec3f(mul(sd.x, inv), mul(sd.y, inv), mul(sd.z, inv)));
    let scanGain = phys[48u];
    let flare = phys[49u];
    let oneMinusFlare = sub(1.0, flare);
    var xyz = vec3f(0.0);
    for (var c = 0u; c < 3u; c++) {
      var v = physExp10(add(logRel[c], scanGain));
      if (v > darkSlideKnee) {
        let over = div(sub(v, darkSlideKnee), darkSlideOneMinusKnee);
        v = add(darkSlideKnee, mul(darkSlideOneMinusKnee, physTanh(over)));
      }
      let aboutW = mul(darkSlideWhite, add(mul(oneMinusFlare, v), flare));
      xyz[c] = mul(aboutW, phys[100u + c]);
    }
    return physMat3(18u, xyz);
  }

  let d = physToneDensity(graded, kind);
  var rel = vec3f(0.0);
  if (kind == 2u) {
    rel = physSilverRelXyz(d.x);
  } else {
    let inv = phys[98u];
    let logRel = cube(params.print, vec3f(mul(d.x, inv), mul(d.y, inv), mul(d.z, inv)));
    rel = vec3f(physExp10(logRel.x), physExp10(logRel.y), physExp10(logRel.z));
  }
  let white = phys[50u];
  let glare = phys[51u];
  let oneMinusGlare = sub(1.0, glare);
  var xyz = vec3f(0.0);
  for (var c = 0u; c < 3u; c++) {
    let t = phys[53u + c];
    let onPaper = mul(white, add(mul(mul(oneMinusGlare, rel[c]), t), mul(mul(glare, t), t)));
    xyz[c] = mul(onPaper, phys[100u + c]);
  }
  return physMat3(18u, xyz);
}

@compute @workgroup_size(16, 16)
fn darkroomFinish(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let idx = id.y * params.dst.z + id.x;
  write3(idx, darkroomEvalFinish(id));
}

fn physCurveLut(base: u32, v: f32) -> f32 {
  let f = mul(clamp(v, 0.0, 1.0), 1023.0);
  let i = min(u32(f), 1022u);
  let t = sub(f, f32(i));
  let a = phys[base + i];
  let b = phys[base + i + 1u];
  return add(a, mul(sub(b, a), t));
}

fn packSrgb8(rec2020: vec3f) -> u32 {
  let r = physMat3(136u, rec2020);
  let luma = vec3f(phys[145u], phys[146u], phys[147u]);
  let yy = clamp(add(add(mul(luma.x, r.x), mul(luma.y, r.y)), mul(luma.z, r.z)), 0.0, 1.0);
  var t = 1.0;
  for (var c = 0u; c < 3u; c++) {
    let cv = r[c];
    if (cv < 0.0) {
      t = min(t, div(yy, max(sub(yy, cv), 1e-9)));
    } else if (cv > 1.0) {
      t = min(t, div(sub(1.0, yy), max(sub(cv, yy), 1e-9)));
    }
  }
  var mapped = r;
  if (t < 1.0) {
    mapped = vec3f(
      add(yy, mul(sub(r.x, yy), t)),
      add(yy, mul(sub(r.y, yy), t)),
      add(yy, mul(sub(r.z, yy), t)),
    );
  }
  let lutBase = bitcast<u32>(phys[148u]);
  var er = physSrgbLut(lutBase, mapped.x);
  var eg = physSrgbLut(lutBase, mapped.y);
  var eb = physSrgbLut(lutBase, mapped.z);
  let curveBase = bitcast<u32>(phys[149u]);
  if (curveBase != 0u) {
    er = physCurveLut(curveBase, er);
    eg = physCurveLut(curveBase + 1024u, eg);
    eb = physCurveLut(curveBase + 2048u, eb);
  }
  let br = u32(add(mul(clamp(er, 0.0, 1.0), 255.0), 0.5));
  let bg = u32(add(mul(clamp(eg, 0.0, 1.0), 255.0), 0.5));
  let bb = u32(add(mul(clamp(eb, 0.0, 1.0), 255.0), 0.5));
  return br | (bg << 8u) | (bb << 16u) | 0xff000000u;
}

@compute @workgroup_size(16, 16)
fn darkroomFinishSrgb8(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let rowStride = select(params.dst.z, params.bounds.z, params.bounds.z != 0u);
  let rec2020 = darkroomEvalFinish(id);
  dst3[id.y * rowStride + id.x] = bitcast<f32>(packSrgb8(rec2020));
}

@compute @workgroup_size(16, 16)
fn filmFinishSrgb8(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let idx = id.y * params.dst.z + id.x;
  let rowStride = select(params.dst.z, params.bounds.z, params.bounds.z != 0u);
  let rec2020 = toned(display(read3(idx)));
  dst3[id.y * rowStride + id.x] = bitcast<f32>(packSrgb8(rec2020));
}

@compute @workgroup_size(16, 16)
fn filmFinishGrainSrgb8(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let idx = id.y * params.dst.z + id.x;
  let rowStride = select(params.dst.z, params.bounds.z, params.bounds.z != 0u);
  let c = read3(idx);
  let z = channelFields(id);
  let plain = display(c);
  let up = display(grained(c, z));
  let down = display(grained(c, -z));
  let rec2020 = toned(vec3f(add(plain.x, mul(sub(up.x, down.x), 0.5)), add(plain.y, mul(sub(up.y, down.y), 0.5)), add(plain.z, mul(sub(up.z, down.z), 0.5))));
  dst3[id.y * rowStride + id.x] = bitcast<f32>(packSrgb8(rec2020));
}

var<workgroup> localHist: array<atomic<u32>, 1024>;

@compute @workgroup_size(16, 16)
fn histogramSrgb8(
  @builtin(global_invocation_id) id: vec3u,
  @builtin(local_invocation_id) lid: vec3u,
) {
  let tid = lid.y * 16u + lid.x;
  for (var k = tid; k < 1024u; k += 256u) {
    atomicStore(&localHist[k], 0u);
  }
  workgroupBarrier();

  let sampledW = params.bounds.y;
  let sampledH = params.bounds.z;
  if (id.x < sampledW && id.y < sampledH) {
    let step = params.count;
    let rowStride = params.bounds.x;
    let word = bitcast<u32>(src3[(id.y * step) * rowStride + (id.x * step)]);
    let r = word & 0xffu;
    let g = (word >> 8u) & 0xffu;
    let b = (word >> 16u) & 0xffu;
    let l = min((r * 54u + g * 183u + b * 19u) >> 8u, 255u);
    atomicAdd(&localHist[r], 1u);
    atomicAdd(&localHist[256u + g], 1u);
    atomicAdd(&localHist[512u + b], 1u);
    atomicAdd(&localHist[768u + l], 1u);
  }
  workgroupBarrier();

  for (var k = tid; k < 1024u; k += 256u) {
    let c = atomicLoad(&localHist[k]);
    if (c != 0u) {
      atomicAdd(&dstHist[k], c);
    }
  }
}

const maskViewColor = 0u;
const maskViewColorOnBw = 1u;
const maskViewImageOnBlack = 2u;
const maskViewImageOnWhite = 3u;
const maskViewWhiteOnBlack = 4u;
const maskViewContour = 5u;

fn maskAlpha(x: i32, y: i32) -> f32 {
  return mul(src1[u32(y) * params.bounds.y + u32(x)], params.slope.x);
}

fn maskInside(x: i32, y: i32) -> bool {
  return maskAlpha(x, y) >= 0.5;
}

fn maskTint(p: vec3f, color: vec3f, a: f32, opacity: f32) -> vec3f {
  return vec3f(
    add(p.x, mul(mul(sub(color.x, p.x), a), opacity)),
    add(p.y, mul(mul(sub(color.y, p.y), a), opacity)),
    add(p.z, mul(mul(sub(color.z, p.z), a), opacity)),
  );
}

fn byteRoundedAway(v: f32) -> u32 {
  let whole = floor(v);
  let rounded = select(whole, add(whole, 1.0), sub(v, whole) >= 0.5);
  return u32(clamp(rounded, 0.0, 255.0));
}

fn byteChannels(word: u32) -> vec3f {
  return vec3f(f32(word & 0xffu), f32((word >> 8u) & 0xffu), f32((word >> 16u) & 0xffu));
}

@compute @workgroup_size(16, 16)
fn maskOverlaySrgb8(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let at = id.y * params.bounds.x + id.x;
  let x = i32(id.x + params.aux.x);
  let y = i32(id.y + params.aux.y);
  let planeW = i32(params.bounds.y);
  let planeH = i32(params.bounds.z);
  let view = params.bounds.w;
  let p = byteChannels(bitcast<u32>(dst3[at]));
  let color = byteChannels(params.aux.z);
  let opacity = div(f32(params.aux.w), 100.0);
  let raw = maskAlpha(x, y);
  let a = clamp(raw, 0.0, 1.0);
  var out = p;
  if (view == maskViewContour) {
    let cur = raw >= 0.5;
    let edge = (x > 0 && maskInside(x - 1, y) != cur)
      || (x + 1 < planeW && maskInside(x + 1, y) != cur)
      || (y > 0 && maskInside(x, y - 1) != cur)
      || (y + 1 < planeH && maskInside(x, y + 1) != cur);
    if (edge && cur) {
      out = vec3f(255.0);
    } else if (edge) {
      out = vec3f(mul(p.x, 0.25), mul(p.y, 0.25), mul(p.z, 0.25));
    } else if (opacity > 0.0) {
      out = maskTint(p, color, a, opacity);
    }
  } else if (view == maskViewColor) {
    out = maskTint(p, color, a, opacity);
  } else if (view == maskViewColorOnBw) {
    let g = add(add(mul(0.2126, p.x), mul(0.7152, p.y)), mul(0.0722, p.z));
    out = maskTint(vec3f(g), color, a, opacity);
  } else if (view == maskViewImageOnBlack) {
    out = vec3f(mul(p.x, a), mul(p.y, a), mul(p.z, a));
  } else if (view == maskViewImageOnWhite) {
    let white = mul(255.0, sub(1.0, a));
    out = vec3f(add(mul(p.x, a), white), add(mul(p.y, a), white), add(mul(p.z, a), white));
  } else if (view == maskViewWhiteOnBlack) {
    out = vec3f(mul(255.0, a));
  }
  dst3[at] = bitcast<f32>(byteRoundedAway(out.x) | (byteRoundedAway(out.y) << 8u) | (byteRoundedAway(out.z) << 16u) | 0xff000000u);
}
