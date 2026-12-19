use rayon::prelude::*;

const NEUTRAL_SEEKING_SHARE: f64 = 30.0;
const TILE_COLS: usize = 6;
const TILE_ROWS: usize = 4;
const TILE_COUNT: usize = TILE_COLS * TILE_ROWS;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrintMeter {
    pub auto_ev: f32,
    pub auto_balance: [f32; 3],
    pub auto_grade: f32,
}

impl Default for PrintMeter {
    fn default() -> Self {
        PrintMeter { auto_ev: 0.0, auto_balance: [0.0; 3], auto_grade: 1.0 }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MeterSpec {
    pub channels: usize,
    pub balance_keep: f64,
    pub headroom_stops: f64,
    pub is_reversal: bool,
}

#[derive(Clone)]
pub struct SemanticSamples {
    pub face: Vec<f32>,
    pub skin: Vec<f32>,
    pub subject: Vec<f32>,
    pub sky: Vec<f32>,
    pub foliage: Vec<f32>,
    pub tile: Vec<u8>,
}

impl SemanticSamples {
    fn memberships(&self, i: usize) -> [f64; 5] {
        [self.face[i], self.skin[i], self.subject[i], self.sky[i], self.foliage[i]].map(|v| f64::from(v.clamp(0.0, 1.0)))
    }

    fn has_signal(&self, n: usize) -> bool {
        let masks = [&self.face, &self.skin, &self.subject, &self.sky, &self.foliage];
        self.tile.len() == n && masks.iter().all(|m| m.len() == n) && masks.into_iter().flatten().any(|&v| v > 1e-4)
    }

    pub(super) fn tile_at(u: f64, v: f64) -> u8 {
        let col = ((u * TILE_COLS as f64) as usize).min(TILE_COLS - 1);
        let row = ((v * TILE_ROWS as f64) as usize).min(TILE_ROWS - 1);
        (row * TILE_COLS + col) as u8
    }
}

fn smoothstep(a: f64, b: f64, x: f64) -> f64 {
    let t = ((x - a) / (b - a).max(1e-9)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn effective_count(weights: &[f64]) -> f64 {
    let mut sum = 0.0f64;
    let mut sq = 0.0f64;
    for &w in weights {
        if w > 0.0 && w.is_finite() {
            sum += w;
            sq += w * w;
        }
    }
    if sq <= 1e-12 { 0.0 } else { (sum * sum) / sq }
}

fn active_tiles(weights: &[f64], tiles: &[u8]) -> usize {
    let mut seen = [false; TILE_COUNT];
    for (&w, &t) in weights.iter().zip(tiles) {
        if w > 1e-3 && (t as usize) < TILE_COUNT {
            seen[t as usize] = true;
        }
    }
    seen.into_iter().filter(|&s| s).count()
}

impl MeterSpec {
    fn min_grade(self) -> f64 {
        if self.is_reversal { 0.94 } else { 0.80 }
    }

    fn headroom(self, grade: f64) -> f64 {
        if self.is_reversal { self.headroom_stops } else { self.headroom_stops / grade }
    }

    fn exposure(self, median: f64, highlights: f64, grade: f64) -> f64 {
        let wanted = -median;
        let mut exposure = if wanted < 0.0 { 0.88 * wanted } else { 0.72 * wanted.min(1.75) };
        exposure += 0.25 * (1.0 - (highlights + exposure)).clamp(0.0, 0.6);
        let excess = (highlights + exposure - self.headroom(grade)).max(0.0);
        if self.is_reversal {
            (exposure - 0.85 * excess).min(0.35)
        } else {
            exposure - 0.85 * excess / (1.0 + excess)
        }
    }
}

fn normalized_weights(weights: &[f64]) -> Option<impl Fn(usize) -> f64 + '_> {
    let sum: f64 = weights.iter().copied().filter(|w| *w > 0.0 && w.is_finite()).sum();
    if sum <= 1e-9 {
        return None;
    }
    Some(move |i: usize| {
        let w = weights[i];
        if w > 0.0 && w.is_finite() { w / sum } else { 0.0 }
    })
}

struct SortedStops<'a> {
    values: &'a [f64],
    order: Vec<usize>,
}

fn f64_total_key(v: f64) -> u64 {
    let b = v.to_bits();
    if (b >> 63) != 0 { !b } else { b ^ (1u64 << 63) }
}

impl<'a> SortedStops<'a> {
    fn new(values: &'a [f64]) -> SortedStops<'a> {
        let n = values.len();
        if n < 2048 {
            let mut order: Vec<usize> = (0..n).collect();
            order.sort_by(|&a, &b| values[a].total_cmp(&values[b]));
            return SortedStops { values, order };
        }
        let mut src: Vec<(u64, u32)> = values
            .iter()
            .enumerate()
            .map(|(i, &v)| (f64_total_key(v), i as u32))
            .collect();
        let mut dst = vec![(0u64, 0u32); n];
        const BITS: u32 = 11;
        const RADIX: usize = 1 << BITS;
        const MASK: u64 = (RADIX - 1) as u64;
        for pass in 0..6u32 {
            let shift = pass * BITS;
            let mut counts = [0u32; RADIX];
            for &(k, _) in &src {
                counts[((k >> shift) & MASK) as usize] += 1;
            }
            if counts.iter().any(|&c| c as usize == n) {
                continue;
            }
            let mut sum = 0u32;
            for c in &mut counts {
                let v = *c;
                *c = sum;
                sum += v;
            }
            for &entry in &src {
                let b = ((entry.0 >> shift) & MASK) as usize;
                let pos = counts[b] as usize;
                counts[b] += 1;
                dst[pos] = entry;
            }
            std::mem::swap(&mut src, &mut dst);
        }
        let order = src.into_iter().map(|(_, i)| i as usize).collect();
        SortedStops { values, order }
    }

    fn quantile_uniform(&self, q: f64) -> f64 {
        let n = self.order.len();
        quantile(n, q, |i| (self.values[self.order[i]], (i + 1) as f64 / n as f64))
    }

    fn quantiles<const N: usize>(&self, weights: &[f64], qs: [f64; N]) -> [f64; N] {
        if weights.iter().all(|&w| w == 1.0) {
            return qs.map(|q| self.quantile_uniform(q));
        }
        let mut total = 0.0;
        let cumulative: Vec<_> = self.order.iter()
            .map(|&i| {
                total += weights[i];
                total
            })
            .collect();
        let total = total.max(1e-8);
        qs.map(|q| quantile(self.order.len(), q, |i| (self.values[self.order[i]], cumulative[i] / total)))
    }

    fn positive_quantiles<const N: usize>(&self, weights: &[f64], qs: [f64; N]) -> Option<[f64; N]> {
        let mut samples = Vec::new();
        let mut total = 0.0;
        for &i in &self.order {
            let weight = weights[i];
            let value = self.values[i];
            if weight > 1e-9 && weight.is_finite() && value.is_finite() {
                total += weight;
                samples.push((value, total));
            }
        }
        if samples.is_empty() {
            return None;
        }
        let total = total.max(1e-8);
        Some(qs.map(|q| quantile(samples.len(), q, |i| (samples[i].0, samples[i].1 / total))))
    }
}

fn interpolate(target: f64, (lo, lower): (f64, f64), (hi, upper): (f64, f64)) -> f64 {
    let t = (target - lower) / (upper - lower).max(1e-12);
    lo + (hi - lo) * t
}

fn quantile(len: usize, q: f64, sample: impl Fn(usize) -> (f64, f64)) -> f64 {
    let target = q / 100.0;
    let mut lo = 0;
    let mut hi = len - 1;
    if target <= sample(lo).1 {
        return sample(lo).0;
    }
    if target >= sample(hi).1 {
        return sample(hi).0;
    }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if sample(mid).1 < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    interpolate(target, sample(lo), sample(hi))
}

pub fn weighted_percentile(values: &[f64], weights: &[f64], q: f64) -> f64 {
    select_weighted(values.iter().copied().zip(weights.iter().copied()), q)
}

fn select_weighted(samples: impl Iterator<Item = (f64, f64)>, q: f64) -> f64 {
    let mut pairs: Vec<_> = samples.collect();
    partition_percentile(&mut pairs, q)
}

fn partition_percentile(pairs: &mut [(f64, f64)], q: f64) -> f64 {
    if pairs.is_empty() {
        return 0.0;
    }
    let total = pairs.iter().map(|&(_, w)| w).sum::<f64>().max(1e-8);
    let fraction = q / 100.0;
    let target = fraction * total;
    let mut lo = 0usize;
    let mut hi = pairs.len();
    let mut prefix = 0.0f64;
    while hi - lo > 64 {
        let mid = lo + (hi - lo) / 2;
        let mut candidates = [pairs[lo].0, pairs[mid].0, pairs[hi - 1].0];
        candidates.sort_unstable_by(f64::total_cmp);
        let pivot = candidates[1];
        let mut lt_w = 0.0f64;
        let mut eq_w = 0.0f64;
        let mut lt_end = lo;
        let mut eq_end = lo;
        for cur in lo..hi {
            match pairs[cur].0.total_cmp(&pivot) {
                std::cmp::Ordering::Less => {
                    lt_w += pairs[cur].1;
                    pairs.swap(cur, eq_end);
                    pairs.swap(eq_end, lt_end);
                    lt_end += 1;
                    eq_end += 1;
                }
                std::cmp::Ordering::Equal => {
                    eq_w += pairs[cur].1;
                    pairs.swap(cur, eq_end);
                    eq_end += 1;
                }
                std::cmp::Ordering::Greater => {}
            }
        }
        if target <= prefix + lt_w {
            hi = lt_end;
        } else if target <= prefix + lt_w + eq_w {
            if lt_end == 0 {
                return pivot;
            }
            let lower = prefix + lt_w;
            let upper = lower + pairs[lt_end].1;
            if target > upper {
                return pivot;
            }
            let previous = pairs[..lt_end].iter().map(|&(v, _)| v).fold(f64::NEG_INFINITY, f64::max);
            return interpolate(fraction, (previous, lower / total), (pivot, upper / total));
        } else {
            prefix += lt_w + eq_w;
            lo = eq_end;
        }
    }
    pairs[lo..hi].sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut acc = prefix;
    let mut prev_val = if lo == 0 {
        pairs[0].0
    } else {
        pairs[..lo].iter().map(|&(v, _)| v).fold(f64::NEG_INFINITY, f64::max)
    };
    let mut prev_cdf = acc / total;
    for (idx, &(val, wt)) in pairs[lo..hi].iter().enumerate() {
        acc += wt;
        let cdf = acc / total;
        if fraction <= cdf {
            if lo == 0 && idx == 0 {
                return val;
            }
            return interpolate(fraction, (prev_val, prev_cdf), (val, cdf));
        }
        prev_val = val;
        prev_cdf = cdf;
    }
    pairs[hi.saturating_sub(1)].0
}

fn plain_median(values: impl Iterator<Item = f64>) -> f64 {
    let mut work: Vec<_> = values.collect();
    if work.is_empty() {
        return 0.0;
    }
    let mid = work.len() / 2;
    let (_, &mut upper, _) = work.select_nth_unstable_by(mid, f64::total_cmp);
    if work.len() % 2 == 1 {
        upper
    } else {
        let lower = work[..mid].iter().copied().fold(f64::NEG_INFINITY, f64::max);
        0.5 * (lower + upper)
    }
}

struct Midtone {
    index: usize,
    saturation: f64,
}

#[derive(Default)]
struct NeutralTile {
    total: f64,
    retained: f64,
    samples: Vec<([f64; 3], f64)>,
}

impl NeutralTile {
    fn median(&self) -> Option<[f64; 3]> {
        if self.samples.len() < 4 || self.total <= 1e-9 || self.retained < 0.35 * self.total {
            return None;
        }
        Some(std::array::from_fn(|c| select_weighted(self.samples.iter().map(|(z, w)| (z[c], *w)), 50.0)))
    }
}

fn centred(rgb: [f64; 3]) -> [f64; 3] {
    let mean = (rgb[0] + rgb[1] + rgb[2]) / 3.0;
    rgb.map(|v| v - mean)
}

impl MeterSpec {
    fn midtones(self, stops: &[f64], colour: &[[f32; 3]], low: f64, high: f64) -> Vec<Midtone> {
        if self.channels <= 1 {
            return Vec::new();
        }
        stops.iter().enumerate()
            .filter(|&(_, &s)| s >= low && s <= high)
            .map(|(index, _)| {
                let [r, g, b] = colour[index];
                Midtone { index, saturation: f64::from(r.max(g).max(b) - r.min(g).min(b)) }
            })
            .collect()
    }

    fn frame_balance(self, band: &[Midtone], colour: &[[f32; 3]], weights: &[f64]) -> [f32; 3] {
        let mut medians = [0.0; 3];
        let active = &mut medians[..self.channels];
        if band.len() > 100 {
            let cut = select_weighted(band.iter().map(|m| (m.saturation, weights[m.index])), NEUTRAL_SEEKING_SHARE);
            let neutral: Vec<_> = band.iter().filter(|m| m.saturation <= cut).map(|m| m.index).collect();
            active.par_iter_mut().enumerate().for_each(|(c, median)| {
                *median = select_weighted(neutral.iter().map(|&i| (f64::from(colour[i][c]), weights[i])), 50.0);
            });
        } else if self.channels > 1 {
            for (c, median) in active.iter_mut().enumerate() {
                *median = plain_median(colour.iter().map(|v| f64::from(v[c])));
            }
        }
        let mean = active.iter().sum::<f64>() / self.channels.max(1) as f64;
        let mut balance = [0.0; 3];
        for (dst, &median) in balance.iter_mut().zip(active.iter()) {
            *dst = (-0.54 * (1.0 - self.balance_keep) * (median - mean)) as f32;
        }
        balance
    }

    fn guided_balance(
        self,
        band: &[Midtone],
        colour: &[[f32; 3]],
        weights: &[f64],
        sem: &SemanticSamples,
        base: [f32; 3],
    ) -> [f32; 3] {
        if band.len() <= 100 {
            return base;
        }
        let neutral: Vec<_> = band.iter()
            .map(|m| {
                let [face, skin, subject, sky, foliage] = sem.memberships(m.index);
                weights[m.index] * (1.0 - face) * (1.0 - skin) * (1.0 - 0.95 * sky) * (1.0 - 0.85 * foliage) * (1.0 - 0.25 * subject)
            })
            .collect();
        let cut = select_weighted(band.iter().zip(&neutral).map(|(m, &w)| (m.saturation, w)), NEUTRAL_SEEKING_SHARE);
        let mut tiles: [NeutralTile; TILE_COUNT] = std::array::from_fn(|_| NeutralTile::default());
        let mut retained = Vec::new();
        for (m, weight) in band.iter().zip(neutral) {
            if m.saturation > cut {
                continue;
            }
            let i = m.index;
            let tile = &mut tiles[(sem.tile[i] as usize).min(TILE_COUNT - 1)];
            tile.total += weights[i];
            if weight > 1e-6 {
                tile.samples.push((centred(colour[i].map(f64::from)), weight));
                tile.retained += weight;
                retained.push(weight);
            }
        }
        if effective_count(&retained) < 128.0 {
            return base;
        }
        let medians: Vec<_> = tiles.par_iter().filter_map(NeutralTile::median).collect();
        if medians.len() < 4 {
            return base;
        }
        let consensus = centred(std::array::from_fn(|c| plain_median(medians.iter().map(|m| m[c]))));
        let deviation = plain_median(medians.iter().map(|m| {
            (m[0] - consensus[0]).abs().max((m[1] - consensus[1]).abs()).max((m[2] - consensus[2]).abs())
        }));
        let confidence = 1.0 - smoothstep(0.015, 0.05, deviation);
        let delta = centred(std::array::from_fn(|c| {
            let target = -0.54 * (1.0 - self.balance_keep) * consensus[c];
            confidence * (target - f64::from(base[c]))
        }));
        let peak = delta[0].abs().max(delta[1].abs()).max(delta[2].abs());
        let scale = if peak > 0.025 { 0.025 / peak } else { 1.0 };
        std::array::from_fn(|c| (f64::from(base[c]) + delta[c] * scale) as f32)
    }
}

impl PrintMeter {
    pub fn measure(
        stops: &[f64],
        colour: &[[f32; 3]],
        weights: &[f64],
        channels: usize,
        balance_keep: f64,
        headroom_stops: f64,
        is_reversal: bool,
    ) -> PrintMeter {
        let spec = MeterSpec { channels, balance_keep, headroom_stops, is_reversal };
        Self::measure_pair(stops, colour, weights, None, spec).0
    }

    pub fn measure_with_semantics(
        stops: &[f64],
        colour: &[[f32; 3]],
        weights: &[f64],
        sem: Option<&SemanticSamples>,
        spec: MeterSpec,
    ) -> PrintMeter {
        Self::measure_pair(stops, colour, weights, sem, spec).1
    }

    pub fn measure_pair(
        stops: &[f64],
        colour: &[[f32; 3]],
        weights: &[f64],
        sem: Option<&SemanticSamples>,
        spec: MeterSpec,
    ) -> (PrintMeter, PrintMeter) {
        if stops.is_empty() {
            let def = PrintMeter::default();
            return (def, def);
        }
        let sorted = SortedStops::new(stops);
        let [p05, p15, p50, p85, p95] = sorted.quantiles(weights, [5.0, 15.0, 50.0, 85.0, 95.0]);
        let spread = (p95 - p05).max(1.0);
        let grade = (5.7 / spread).powf(0.38).clamp(spec.min_grade(), 1.24);
        let band = spec.midtones(stops, colour, p15, p85);
        let legacy = PrintMeter {
            auto_ev: spec.exposure(p50, p95, grade) as f32,
            auto_balance: spec.frame_balance(&band, colour, weights),
            auto_grade: grade as f32,
        };
        let n = stops.len();
        let Some(sem) = sem.filter(|s| s.has_signal(n)) else {
            return (legacy, legacy);
        };

        let mut face_w = Vec::with_capacity(n);
        let mut subj_w = Vec::with_capacity(n);
        let mut ctx_w = Vec::with_capacity(n);
        for (i, &w) in weights.iter().enumerate().take(n) {
            let [face, skin, subject, sky, foliage] = sem.memberships(i);
            face_w.push(face * (0.75 + 0.25 * skin));
            subj_w.push(subject * (1.0 - sky) * (1.0 - 0.5 * foliage));
            ctx_w.push(w * (1.0 - 0.50 * sky) * (1.0 - 0.20 * foliage));
        }

        let confidence = |w: &[f64]| {
            if active_tiles(w, &sem.tile) >= 2 { smoothstep(24.0, 96.0, effective_count(w)) } else { 0.0 }
        };
        let g_face = confidence(&face_w);
        let g_subj = confidence(&subj_w);
        let face_stops = if g_face > 0.0 { sorted.positive_quantiles(&face_w, [10.0, 50.0, 90.0]) } else { None };
        let mut auto_ev = f64::from(legacy.auto_ev);
        if !spec.is_reversal && (g_face > 0.0 || g_subj > 0.0) {
            let a_face = 0.20 * g_face;
            let a_subj = 0.08 * (1.0 - g_face) * g_subj;
            if let Some(w0_norm) = normalized_weights(weights) {
                let face_norm = normalized_weights(&face_w);
                let subj_norm = normalized_weights(&subj_w);
                let mut w_mid = vec![0.0f64; n];
                let base_share = (1.0 - a_face - a_subj).max(0.0);
                for (i, weight) in w_mid.iter_mut().enumerate() {
                    *weight = base_share * w0_norm(i)
                        + face_norm.as_ref().map_or(0.0, |face| a_face * face(i))
                        + subj_norm.as_ref().map_or(0.0, |subject| a_subj * subject(i));
                }
                let [p50_mid] = sorted.quantiles(&w_mid, [50.0]);
                let p95_u = sorted.quantile_uniform(95.0);
                let grade = f64::from(legacy.auto_grade);
                let cand_ev = spec.exposure(p50_mid, p95, grade);
                let delta = cand_ev - f64::from(legacy.auto_ev);
                let slack = (spec.headroom(grade) - p95.max(p95_u) - f64::from(legacy.auto_ev)).max(0.0);
                let active_q50 = if g_face >= g_subj {
                    face_stops.map(|[_, median, _]| median)
                } else {
                    sorted.positive_quantiles(&subj_w, [50.0]).map(|[median]| median)
                };
                let [ctx_q50] = sorted.positive_quantiles(&ctx_w, [50.0]).unwrap_or([p50_mid]);
                let gap = active_q50.map_or(0.0, |aq| ctx_q50 - aq);
                let intent = 1.0 - 0.85 * smoothstep(2.5, 4.0, gap);
                let clamped = delta.clamp(-0.18, slack.min(0.28));
                auto_ev = f64::from(legacy.auto_ev) + clamped * if delta > 0.0 { intent } else { 1.0 };
            }
        }

        let auto_balance = spec.guided_balance(&band, colour, weights, sem, legacy.auto_balance);
        let mut auto_grade = f64::from(legacy.auto_grade);
        if let Some([f10, _, f90]) = face_stops {
            let frame_spread = sorted.quantile_uniform(95.0) - sorted.quantile_uniform(5.0);
            let face_spread = f90 - f10;
            let soften = 0.04 * g_face * smoothstep(2.5, 4.5, face_spread) * smoothstep(4.5, 6.5, frame_spread);
            auto_grade = (auto_grade - soften).clamp(spec.min_grade(), 1.24);
        }

        (legacy, PrintMeter { auto_ev: auto_ev as f32, auto_balance, auto_grade: auto_grade as f32 })
    }
}

pub fn meter_for_highlights(y_samples: &[f32]) -> f32 {
    if y_samples.is_empty() {
        return 0.0;
    }
    let mut stops: Vec<f64> = y_samples.iter().map(|&y| (f64::from(y.max(1e-5)) / 0.18).log2()).collect();
    let pos = (stops.len() - 1) as f64 * 0.97;
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(stops.len() - 1);
    let frac = pos - lo as f64;
    let (_, &mut lo_val, right) = stops.select_nth_unstable_by(lo, f64::total_cmp);
    let hi_val = if hi == lo { lo_val } else { right.iter().copied().fold(f64::INFINITY, f64::min) };
    let bright = lo_val + (hi_val - lo_val) * frac;
    (-0.85 * (bright - 1.75).clamp(0.0, 2.0)) as f32
}
