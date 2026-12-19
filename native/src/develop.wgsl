@group(0) @binding(12) var<storage, read> devBase: array<f32>;
@group(0) @binding(13) var<storage, read> devClarity: array<f32>;
@group(0) @binding(14) var<storage, read> devTexture: array<f32>;
@group(0) @binding(15) var<storage, read> devDark: array<f32>;

const infinityBits = 0x7f800000u;
const developLogFlag = 1u;
const developClarityFlag = 2u;
const developTextureFlag = 4u;
const developDarkFlag = 8u;

const libmExpTableAt = 0u;
const libmExp2PolyAt = 256u;
const libmExpPolyAt = 260u;
const libmExpScaleAt = 264u;
const libmExpShiftAt = 266u;
const libmLog2PolyAt = 268u;
const libmLog2TableAt = 276u;
const libmLog2OffsetAt = 536u;
const fastExpTableAt = 537u;
const fastExp2PolyAt = 793u;
const fastExpPolyAt = 797u;
const fastExpScaleAt = 801u;
const fastLog2PolyAt = 804u;
const fastLog2TableAt = 812u;
const fastTolerance = bitcast<f32>(0x2b800000u);
const fastHalfway = bitcast<f32>(0x3efffff0u);

const grey18 = bitcast<f32>(0x3e3851ecu);
const lumMin = bitcast<f32>(0x33d6bf95u);
const lutMinEv = bitcast<f32>(0xc1600000u);
const lutSpanEv = bitcast<f32>(0x41c00000u);
const yMin = bitcast<f32>(0x3089705fu);
const tMin = bitcast<f32>(0x358637bdu);
const dev095 = bitcast<f32>(0x3f733333u);
const dev012 = bitcast<f32>(0x3df5c28fu);
const dev07 = bitcast<f32>(0x3f333333u);
const dev035 = bitcast<f32>(0x3eb33333u);
const dev065 = bitcast<f32>(0x3f266666u);
const dev09 = bitcast<f32>(0x3f666666u);
const dev17 = bitcast<f32>(0x3fd9999au);
const dev085 = bitcast<f32>(0x3f59999au);
const dev32 = bitcast<f32>(0x404ccccdu);
const dev11 = bitcast<f32>(0x3f8ccccdu);
const dev06 = bitcast<f32>(0x3f19999au);
const dev13 = bitcast<f32>(0x3fa66666u);
const dev08 = bitcast<f32>(0x3f4ccccdu);
const dev025 = bitcast<f32>(0x3e800000u);
const dev015 = bitcast<f32>(0x3e19999au);
const dev04 = bitcast<f32>(0x3ecccccdu);
const dev16 = bitcast<f32>(0x3fcccccdu);
const dev48 = bitcast<f32>(0x4099999au);
const dev03 = bitcast<f32>(0x3e99999au);
const dev28 = bitcast<f32>(0x40333333u);
const dev25 = bitcast<f32>(0x40200000u);

struct Dbl {
  s: u32,
  e: i32,
  hi: u32,
  lo: u32,
}

fn dblZero() -> Dbl {
  return Dbl(0u, 0, 0u, 0u);
}

fn dblIsZero(d: Dbl) -> bool {
  return (d.hi | d.lo) == 0u;
}

fn dblBits(hi: u32, lo: u32) -> Dbl {
  let f = (hi >> 20u) & 0x7ffu;
  if (f == 0u) {
    return Dbl(hi >> 31u, 0, 0u, 0u);
  }
  return Dbl(hi >> 31u, i32(f) - 1023, (hi & 0xfffffu) | 0x100000u, lo);
}

fn dblAt(at: u32) -> Dbl {
  return dblBits(taps[at + 1u], taps[at]);
}

fn dblOf(x: f32) -> Dbl {
  let b = bitcast<u32>(x);
  let s = b >> 31u;
  let f = (b >> 23u) & 0xffu;
  var m = b & 0x7fffffu;
  var e = i32(f) - 127;
  if (f == 0u) {
    if (m == 0u) {
      return Dbl(s, 0, 0u, 0u);
    }
    let shift = countLeadingZeros(m) - 8u;
    m = m << shift;
    e = -126 - i32(shift);
  } else {
    m = m | 0x800000u;
  }
  return Dbl(s, e, m >> 3u, m << 29u);
}

fn dblInt(k: i32) -> Dbl {
  if (k == 0) {
    return dblZero();
  }
  let s = select(0u, 1u, k < 0);
  let a = select(u32(k), u32(-k), k < 0);
  let top = 31 - i32(countLeadingZeros(a));
  let sh = 52 - top;
  if (sh >= 32) {
    return Dbl(s, top, a << u32(sh - 32), 0u);
  }
  return Dbl(s, top, a >> u32(32 - sh), a << u32(sh));
}

fn dblNeg(d: Dbl) -> Dbl {
  return Dbl(d.s ^ 1u, d.e, d.hi, d.lo);
}

fn wideMul(a: u32, b: u32) -> vec2u {
  let a0 = a & 0xffffu;
  let a1 = a >> 16u;
  let b0 = b & 0xffffu;
  let b1 = b >> 16u;
  let p00 = a0 * b0;
  let p01 = a0 * b1;
  let p10 = a1 * b0;
  let p11 = a1 * b1;
  let mid = (p00 >> 16u) + (p01 & 0xffffu) + (p10 & 0xffffu);
  return vec2u(p11 + (p01 >> 16u) + (p10 >> 16u) + (mid >> 16u), (p00 & 0xffffu) | (mid << 16u));
}

fn wideAddAt(w: ptr<function, array<u32, 6>>, at: u32, v: u32) {
  var carry = v;
  var k = at;
  while (carry != 0u && k < 6u) {
    let s = (*w)[k] + carry;
    carry = select(0u, 1u, s < (*w)[k]);
    (*w)[k] = s;
    k += 1u;
  }
}

fn wideProduct(a: Dbl, b: Dbl) -> array<u32, 6> {
  var w = array<u32, 6>(0u, 0u, 0u, 0u, 0u, 0u);
  let x = array<u32, 2>(a.lo, a.hi);
  let y = array<u32, 2>(b.lo, b.hi);
  for (var i = 0u; i < 2u; i++) {
    for (var j = 0u; j < 2u; j++) {
      let p = wideMul(x[i], y[j]);
      wideAddAt(&w, i + j, p.y);
      wideAddAt(&w, i + j + 1u, p.x);
    }
  }
  return w;
}

fn wideShl(w: array<u32, 6>, n: u32) -> array<u32, 6> {
  var o = array<u32, 6>(0u, 0u, 0u, 0u, 0u, 0u);
  let q = n / 32u;
  let r = n % 32u;
  for (var k = 0u; k < 6u; k++) {
    if (k < q) {
      continue;
    }
    var v = w[k - q] << r;
    if (r != 0u && k > q) {
      v = v | (w[k - q - 1u] >> (32u - r));
    }
    o[k] = v;
  }
  return o;
}

fn wideShr(w: array<u32, 6>, n: u32) -> array<u32, 6> {
  var o = array<u32, 6>(0u, 0u, 0u, 0u, 0u, 0u);
  let q = n / 32u;
  let r = n % 32u;
  for (var k = 0u; k < 6u; k++) {
    let src = k + q;
    if (src >= 6u) {
      continue;
    }
    var v = w[src] >> r;
    if (r != 0u && src + 1u < 6u) {
      v = v | (w[src + 1u] << (32u - r));
    }
    o[k] = v;
  }
  return o;
}

fn wideShrJam(w: array<u32, 6>, n: u32) -> array<u32, 6> {
  if (n == 0u) {
    return w;
  }
  var any = 0u;
  for (var k = 0u; k < 6u; k++) {
    any = any | w[k];
  }
  if (n >= 192u) {
    return array<u32, 6>(select(0u, 1u, any != 0u), 0u, 0u, 0u, 0u, 0u);
  }
  let q = n / 32u;
  let r = n % 32u;
  var lost = 0u;
  for (var k = 0u; k < 6u; k++) {
    if (k < q) {
      lost = lost | w[k];
    }
  }
  if (r != 0u && q < 6u) {
    lost = lost | (w[q] << (32u - r));
  }
  var o = wideShr(w, n);
  o[0] = o[0] | select(0u, 1u, lost != 0u);
  return o;
}

fn wideGe(a: array<u32, 6>, b: array<u32, 6>) -> bool {
  for (var k = 5i; k >= 0; k--) {
    if (a[k] != b[k]) {
      return a[k] > b[k];
    }
  }
  return true;
}

fn wideAdd(a: array<u32, 6>, b: array<u32, 6>) -> array<u32, 6> {
  var o = array<u32, 6>(0u, 0u, 0u, 0u, 0u, 0u);
  var c = 0u;
  for (var k = 0u; k < 6u; k++) {
    let s = a[k] + b[k];
    let c1 = select(0u, 1u, s < a[k]);
    let t = s + c;
    let c2 = select(0u, 1u, t < s);
    o[k] = t;
    c = c1 | c2;
  }
  return o;
}

fn wideSub(a: array<u32, 6>, b: array<u32, 6>) -> array<u32, 6> {
  var o = array<u32, 6>(0u, 0u, 0u, 0u, 0u, 0u);
  var borrow = 0u;
  for (var k = 0u; k < 6u; k++) {
    let d = a[k] - b[k];
    let b1 = select(0u, 1u, a[k] < b[k]);
    let t = d - borrow;
    let b2 = select(0u, 1u, d < borrow);
    o[k] = t;
    borrow = b1 | b2;
  }
  return o;
}

fn wideBit(w: array<u32, 6>, i: i32) -> u32 {
  if (i < 0) {
    return 0u;
  }
  return (w[u32(i) / 32u] >> (u32(i) % 32u)) & 1u;
}

fn wideBelow(w: array<u32, 6>, i: i32) -> bool {
  if (i <= 0) {
    return false;
  }
  let q = u32(i) / 32u;
  let r = u32(i) % 32u;
  for (var k = 0u; k < 6u; k++) {
    if (k < q && w[k] != 0u) {
      return true;
    }
  }
  return r != 0u && (w[q] & ((1u << r) - 1u)) != 0u;
}

fn wideRound(w: array<u32, 6>, e0: i32, s: u32) -> Dbl {
  var msb = -1;
  for (var k = 5i; k >= 0; k--) {
    if (w[k] != 0u) {
      msb = k * 32 + 31 - i32(countLeadingZeros(w[k]));
      break;
    }
  }
  if (msb < 0) {
    return dblZero();
  }
  let shift = msb - 52;
  var m = w;
  if (shift <= 0) {
    m = wideShl(w, u32(-shift));
  } else {
    m = wideShr(w, u32(shift));
  }
  var hi = m[1];
  var lo = m[0];
  var e = msb + e0;
  if (shift > 0 && wideBit(w, shift - 1) == 1u && (wideBelow(w, shift - 1) || (lo & 1u) == 1u)) {
    lo = lo + 1u;
    if (lo == 0u) {
      hi = hi + 1u;
    }
    if (hi == 0x200000u) {
      hi = 0x100000u;
      e = e + 1;
    }
  }
  return Dbl(s, e, hi, lo);
}

fn dblFma(a: Dbl, b: Dbl, c: Dbl) -> Dbl {
  let productZero = dblIsZero(a) || dblIsZero(b);
  let addendZero = dblIsZero(c);
  if (productZero && addendZero) {
    return dblZero();
  }
  var x = wideShl(wideProduct(a, b), 75u);
  var xe = a.e + b.e - 179;
  let xs = a.s ^ b.s;
  var y = wideShl(array<u32, 6>(c.lo, c.hi, 0u, 0u, 0u, 0u), 128u);
  let ye = c.e - 180;
  let ys = c.s;
  if (productZero) {
    return wideRound(y, ye, ys);
  }
  if (addendZero) {
    return wideRound(x, xe, xs);
  }
  if (xe >= ye) {
    y = wideShrJam(y, u32(xe - ye));
  } else {
    x = wideShrJam(x, u32(ye - xe));
    xe = ye;
  }
  if (xs == ys) {
    return wideRound(wideAdd(x, y), xe, xs);
  }
  if (wideGe(x, y)) {
    return wideRound(wideSub(x, y), xe, xs);
  }
  return wideRound(wideSub(y, x), xe, ys);
}

fn dblToF32(d: Dbl) -> f32 {
  if (dblIsZero(d)) {
    return bitcast<f32>(d.s << 31u);
  }
  if (d.e > 127) {
    return bitcast<f32>((d.s << 31u) | infinityBits);
  }
  let shift = 29 + max(-126 - d.e, 0);
  if (shift > 54) {
    return bitcast<f32>(d.s << 31u);
  }
  let w = array<u32, 6>(d.lo, d.hi, 0u, 0u, 0u, 0u);
  var m = wideShr(w, u32(shift))[0];
  if (wideBit(w, shift - 1) == 1u && (wideBelow(w, shift - 1) || (m & 1u) == 1u)) {
    m = m + 1u;
  }
  var biased = 0u;
  if (d.e >= -126) {
    biased = u32(d.e + 127);
  }
  var bits = (biased << 23u) + m;
  if (biased > 0u) {
    bits = bits - 0x800000u;
  }
  return bitcast<f32>((d.s << 31u) | bits);
}


struct Ff {
  hi: f32,
  lo: f32,
}

fn ffAt(at: u32) -> Ff {
  return Ff(bitcast<f32>(taps[at]), bitcast<f32>(taps[at + 1u]));
}

fn ffQuick(a: f32, b: f32) -> Ff {
  let s = add(a, b);
  return Ff(s, sub(b, sub(s, a)));
}

fn ffTwoSum(a: f32, b: f32) -> Ff {
  let s = add(a, b);
  let bb = sub(s, a);
  return Ff(s, add(sub(a, sub(s, bb)), sub(b, bb)));
}

fn ffTwoProd(a: f32, b: f32) -> Ff {
  let p = mul(a, b);
  return Ff(p, exact(fma(a, b, -p)));
}

fn ffAdd(a: Ff, b: Ff) -> Ff {
  let s = ffTwoSum(a.hi, b.hi);
  return ffQuick(s.hi, add(s.lo, add(a.lo, b.lo)));
}

fn ffMulF(a: Ff, b: f32) -> Ff {
  let p = ffTwoProd(a.hi, b);
  let q = ffTwoProd(a.lo, b);
  return ffAdd(Ff(p.hi, p.lo), ffQuick(q.hi, q.lo));
}

fn ffMul(a: Ff, b: Ff) -> Ff {
  let p = ffTwoProd(a.hi, b.hi);
  return ffQuick(p.hi, add(p.lo, add(mul(a.hi, b.lo), mul(a.lo, b.hi))));
}

fn ffSettled(y: Ff) -> vec2f {
  if (y.lo == 0.0) {
    return vec2f(y.hi, 1.0);
  }
  let toward = select(bitcast<u32>(y.hi) - 1u, bitcast<u32>(y.hi) + 1u, (y.lo > 0.0) == (y.hi > 0.0));
  let neighbour = bitcast<f32>(toward);
  let half = mul(abs(sub(neighbour, y.hi)), 0.5);
  let margin = abs(sub(abs(y.lo), half));
  let value = select(y.hi, neighbour, abs(y.lo) > half);
  return vec2f(value, select(0.0, 1.0, margin > mul(abs(y.hi), fastTolerance)));
}

fn ffExpScaled(t: Ff, c0: Ff, c1: Ff, r: Ff, scale: i32) -> vec2f {
  let q = ffAdd(ffMul(c0, r), c1);
  let p = ffMul(q, r);
  let y = ffSettled(ffAdd(t, ffMul(t, p)));
  if (y.y == 0.0 || scale < -125) {
    return vec2f(0.0, 0.0);
  }
  return vec2f(ldexp(y.x, scale), 1.0);
}

fn ffExp2(x: f32, k: i32, r: f32) -> vec2f {
  let t = ffAt(fastExpTableAt + 2u * u32(k & 127));
  return ffExpScaled(t, ffAt(fastExp2PolyAt), ffAt(fastExp2PolyAt + 2u), Ff(r, 0.0), k >> 7u);
}

fn ffExpOf(x: f32) -> vec2f {
  let p = ffTwoProd(bitcast<f32>(taps[fastExpScaleAt]), x);
  let q = ffTwoProd(bitcast<f32>(taps[fastExpScaleAt + 1u]), x);
  let z = ffAdd(p, ffQuick(q.hi, add(q.lo, mul(bitcast<f32>(taps[fastExpScaleAt + 2u]), x))));
  let kf = round(z.hi);
  let r = ffTwoSum(sub(z.hi, kf), z.lo);
  if (abs(r.hi) > fastHalfway) {
    return vec2f(0.0, 0.0);
  }
  let k = i32(kf);
  let t = ffAt(fastExpTableAt + 2u * u32(k & 127));
  return ffExpScaled(t, ffAt(fastExpPolyAt), ffAt(fastExpPolyAt + 2u), r, k >> 7u);
}

fn ffLog2(e: i32, mant: u32, idx: u32) -> vec2f {
  let m = bitcast<f32>(mant | 0x3f800000u);
  let entry = fastLog2TableAt + 4u * idx;
  let inv = ffAt(entry);
  let p = ffTwoProd(inv.hi, m);
  let q = ffTwoProd(inv.lo, m);
  let z = ffAdd(ffTwoSum(sub(p.hi, 1.0), p.lo), ffQuick(q.hi, q.lo));
  var h = ffAt(fastLog2PolyAt);
  h = ffAdd(ffMul(h, z), ffAt(fastLog2PolyAt + 2u));
  h = ffAdd(ffMul(h, z), ffAt(fastLog2PolyAt + 4u));
  h = ffAdd(ffMul(h, z), ffAt(fastLog2PolyAt + 6u));
  h = ffAdd(ffMul(h, z), ffAt(entry + 2u));
  return ffSettled(ffAdd(Ff(f32(e), 0.0), h));
}

fn libmScaled(k: i32) -> Dbl {
  let at = libmExpTableAt + 2u * u32(k & 127);
  let t = dblAt(at);
  return Dbl(t.s, t.e + (k >> 7u), t.hi, t.lo);
}

fn libmExp2(x: f32) -> f32 {
  let b = bitcast<u32>(x);
  if (((b >> 23u) & 0xffu) >= 0x87u) {
    return select(bitcast<f32>(infinityBits | params.zero), 0.0, x < 0.0);
  }
  let k = i32(round(mul(x, 128.0)));
  let rf = sub(x, mul(f32(k), 0.0078125));
  let fast = ffExp2(x, k, rf);
  if (fast.y != 0.0) {
    return fast.x;
  }
  let r = dblOf(rf);
  let s = libmScaled(k);
  let p = dblFma(dblAt(libmExp2PolyAt), r, dblAt(libmExp2PolyAt + 2u));
  let q = dblFma(p, r, dblZero());
  return dblToF32(dblFma(q, s, s));
}

fn libmExp(x: f32) -> f32 {
  let b = bitcast<u32>(x);
  if (((b >> 23u) & 0xffu) >= 0x86u) {
    return select(bitcast<f32>(infinityBits | params.zero), 0.0, x < 0.0);
  }
  let fast = ffExpOf(x);
  if (fast.y != 0.0) {
    return fast.x;
  }
  let xd = dblOf(x);
  let a = dblAt(libmExpScaleAt);
  let rounded = dblFma(a, xd, dblAt(libmExpShiftAt));
  let k = bitcast<i32>(rounded.lo);
  let r = dblFma(a, xd, dblNeg(dblInt(k)));
  let s = libmScaled(k);
  let p = dblFma(dblAt(libmExpPolyAt), r, dblAt(libmExpPolyAt + 2u));
  let q = dblFma(p, r, dblZero());
  return dblToF32(dblFma(q, s, s));
}

fn libmLog2(x: f32) -> f32 {
  var b = bitcast<u32>(x);
  if (b < 0x800000u) {
    b = bitcast<u32>(sub(bitcast<f32>(b | 0x3f800000u), 1.0)) - 0x3f000000u;
  }
  let e = bitcast<i32>(taps[libmLog2OffsetAt] + b) >> 23u;
  let mant = b & 0x7fffffu;
  let idx = (mant + 0x10000u) >> 17u;
  let fast = ffLog2(e, mant, idx);
  if (fast.y != 0.0) {
    return fast.x;
  }
  let m = Dbl(0u, 0, (mant | 0x800000u) >> 3u, mant << 29u);
  let one = Dbl(0u, 0, 0x100000u, 0u);
  let entry = libmLog2TableAt + 4u * idx;
  let z = dblFma(m, dblAt(entry), dblNeg(one));
  var p = dblFma(z, dblAt(libmLog2PolyAt), dblAt(libmLog2PolyAt + 2u));
  p = dblFma(z, p, dblAt(libmLog2PolyAt + 4u));
  p = dblFma(z, p, dblAt(libmLog2PolyAt + 6u));
  p = dblFma(z, p, dblAt(entry + 2u));
  return dblToF32(dblFma(one, dblInt(e), p));
}

fn squareBelow(r: u32, hi: u32, lo: u32) -> bool {
  let sq = wideMul(r, r);
  return sq.x < hi || (sq.x == hi && sq.y <= lo);
}

fn exactSqrt(x: f32) -> f32 {
  let b = bitcast<u32>(x);
  if ((b & 0x7fffffffu) == 0u || (b >> 31u) != 0u) {
    return x;
  }
  let field = (b >> 23u) & 0xffu;
  var mant = (b & 0x7fffffu) | 0x800000u;
  var p = i32(field) - 150;
  if (field == 0u) {
    let shift = countLeadingZeros(b) - 8u;
    mant = b << shift;
    p = -149 - i32(shift);
  }
  var s = 24u;
  if ((p & 1) != 0) {
    mant = mant << 1u;
    p = p - 1;
    s = 22u;
  }
  let hi = mant >> (32u - s);
  let lo = mant << s;
  let half = (p - i32(s)) / 2;
  var r = u32(round(sqrt(ldexp(f32(mant), i32(s)))));
  for (var k = 0u; k < 4u; k++) {
    if (!squareBelow(r, hi, lo)) {
      r = r - 1u;
    }
  }
  for (var k = 0u; k < 4u; k++) {
    if (squareBelow(r + 1u, hi, lo)) {
      r = r + 1u;
    }
  }
  let sq = wideMul(r, r);
  let remLo = lo - sq.y;
  let remHi = hi - sq.x - select(0u, 1u, lo < sq.y);
  if (remHi != 0u || remLo > r) {
    r = r + 1u;
  }
  return ldexp(f32(r), half);
}

fn smoothed(e0: f32, e1: f32, x: f32) -> f32 {
  let t = clamp(div(sub(x, e0), sub(e1, e0)), 0.0, 1.0);
  return mul(mul(t, t), sub(3.0, mul(2.0, t)));
}

fn luma2020Of(c: vec3f) -> f32 {
  return add(add(mul(c.x, luma2020.x), mul(c.y, luma2020.y)), mul(c.z, luma2020.z));
}

fn logLum(c: vec3f) -> f32 {
  return libmLog2(div(max(luma2020Of(c), lumMin), grey18));
}

fn scaled3(c: vec3f, g: f32) -> vec3f {
  return vec3f(mul(c.x, g), mul(c.y, g), mul(c.z, g));
}

fn developed(i: u32) -> vec3f {
  let raw = read3(i);
  let gain = params.slope.x;
  let ev = params.slope.y;
  let hl = params.slope.z;
  let sh = params.slope.w;
  let clar = params.awg[0].x;
  let tex = params.awg[0].y;
  let dehaze = params.awg[0].z;
  let sharpen = params.awg[0].w;
  let sharpenMask = params.awg[1].x;
  let air = params.awg[1].y;
  let airPre = params.awg[1].z;
  let flags = params.flags;
  var c = raw;
  if (gain != 1.0) {
    c = scaled3(raw, gain);
  }
  let hasLog = (flags & developLogFlag) != 0u;
  var lPre = 0.0;
  if (hasLog) {
    lPre = src1[i];
  }
  let l0 = add(lPre, ev);
  if (dehaze != 0.0 && (flags & developDarkFlag) != 0u) {
    let d = clamp(div(devDark[i], airPre), 0.0, 1.0);
    if (dehaze > 0.0) {
      let t = max(sub(1.0, mul(mul(dev095, min(dehaze, 1.0)), d)), dev012);
      let veil = mul(air, sub(1.0, t));
      c = vec3f(max(div(sub(c.x, veil), t), 0.0), max(div(sub(c.y, veil), t), 0.0), max(div(sub(c.z, veil), t), 0.0));
    } else {
      let k = mul(mul(min(-dehaze, 1.0), dev07), add(dev035, mul(dev065, d)));
      let towards = mul(air, dev09);
      c = vec3f(add(c.x, mul(sub(towards, c.x), k)), add(c.y, mul(sub(towards, c.y), k)), add(c.z, mul(sub(towards, c.z), k)));
    }
  }
  var l1 = l0;
  if (dehaze != 0.0) {
    l1 = logLum(c);
  }
  let shift = sub(l1, l0);
  var base = 0.0;
  if (hasLog) {
    base = add(add(devBase[i], ev), shift);
  }
  var delta = 0.0;
  if (hl != 0.0 || sh != 0.0) {
    let ws = sub(1.0, smoothed(-dev48, dev03, base));
    let wh = smoothed(-1.0, dev28, base);
    delta = add(delta, add(mul(mul(mul(sh, dev17), ws), exactSqrt(ws)), mul(mul(hl, dev17), wh)));
  }
  if (clar != 0.0 && (flags & developClarityFlag) != 0u) {
    let det = clamp(sub(lPre, devClarity[i]), -dev25, dev25);
    let q = div(base, dev32);
    let mid = libmExp(-mul(q, q));
    delta = add(delta, mul(mul(mul(clar, dev085), det), add(dev035, mul(dev065, mid))));
  }
  if ((tex != 0.0 || sharpen != 0.0) && (flags & developTextureFlag) != 0u) {
    let det = sub(lPre, devTexture[i]);
    let tame = sub(1.0, mul(dev06, smoothed(dev04, dev16, abs(det))));
    delta = add(delta, mul(mul(mul(tex, dev11), clamp(det, -1.0, 1.0)), tame));
    if (sharpen != 0.0) {
      var m = 1.0;
      if (sharpenMask > 0.0) {
        let lo = mul(sharpenMask, dev025);
        m = smoothed(lo, add(lo, dev015), abs(det));
      }
      delta = add(delta, mul(mul(mul(sharpen, dev13), clamp(det, -dev08, dev08)), m));
    }
  }
  if (delta != 0.0) {
    c = scaled3(c, libmExp2(delta));
  }
  return c;
}

@compute @workgroup_size(16, 16)
fn developScene(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let i = id.y * params.dst.z + id.x;
  write3(i, developed(i));
}

fn toneApplied(y: f32) -> f32 {
  if (y <= 0.0) {
    return 0.0;
  }
  let ev = libmLog2(div(y, grey18));
  let f = mul(clamp(div(sub(ev, lutMinEv), lutSpanEv), 0.0, 1.0), 4095.0);
  let i = min(u32(f), 4094u);
  let t = sub(f, f32(i));
  let lo = tables[i];
  let v = add(lo, mul(sub(tables[i + 1u], lo), t));
  if (ev < lutMinEv) {
    return mul(v, div(y, params.awg[1].w));
  }
  return v;
}

fn chromaScale(o: f32) -> f32 {
  let f = mul(clamp(o, 0.0, 1.0), 7.0);
  let i = min(u32(f), 6u);
  let t = sub(f, f32(i));
  let a = tables[4096u + i];
  let b = tables[4097u + i];
  if (a == b) {
    return a;
  }
  return add(a, mul(sub(b, a), t));
}

fn displayed(c: vec3f) -> vec3f {
  let yl = luma2020Of(c);
  let o = toneApplied(yl);
  var d = vec3f(0.0);
  if (yl > yMin) {
    d = vec3f(div(mul(c.x, o), yl), div(mul(c.y, o), yl), div(mul(c.z, o), yl));
  }
  let k = chromaScale(o);
  if (k != 1.0) {
    d = vec3f(add(o, mul(sub(d.x, o), k)), add(o, mul(sub(d.y, o), k)), add(o, mul(sub(d.z, o), k)));
  }
  let mx = max(max(d.x, d.y), d.z);
  if (mx > 1.0) {
    let t = clamp(div(sub(mx, 1.0), max(sub(mx, o), tMin)), 0.0, 1.0);
    d = vec3f(add(d.x, mul(sub(o, d.x), t)), add(d.y, mul(sub(o, d.y), t)), add(d.z, mul(sub(o, d.z), t)));
  }
  return d;
}

@compute @workgroup_size(16, 16)
fn developSrgb8(@builtin(global_invocation_id) id: vec3u) {
  if (outside(id)) {
    return;
  }
  let i = id.y * params.dst.z + id.x;
  let rowStride = select(params.dst.z, params.bounds.z, params.bounds.z != 0u);
  dst3[id.y * rowStride + id.x] = bitcast<f32>(packSrgb8(displayed(developed(i))));
}
