use crate::darkroom::{Darkroom, GrainPlan, MeterGrid, PrintMeter, SpatialPlan, exposure as dark_exp, halation as dark_hal, pack as dark_pack};
use crate::film::{CubeLut, Developer, Scan, Scene, Textured, Toned, contrast_slope, exp2_table, log2_table, next_id};
use crate::dust;
use crate::grain::{self, Field, Grain, GrainParams};
use crate::grain_tables::DOMAIN;
use crate::halation;
use crate::pyramid::Span;
use crate::texture::{self, Guide, Region, Size, Tap, TextureParams};
use crate::halation_tables::{F_BELOW_SLOPE, F_GRID, FROM_DWG, KAPPA, MASK_COEF, TO_DWG};
use crate::texture_tables::{BASE, BEND2, BEND3, CHROMA, GAIN_HIGH, GAIN_LOW, KNEE, KNEE_TAIL, TONE};
use lightcraft_engine::pipeline::{DisplayParams, MaskView, ScenePlanes};
use std::any::Any;
use std::sync::{Arc, Mutex, Weak};

const DWG: [[f32; 3]; 6] = [TO_DWG[0], TO_DWG[1], TO_DWG[2], FROM_DWG[0], FROM_DWG[1], FROM_DWG[2]];
const MASK: [f32; 21] = {
    let mut m = [0.0f32; 21];
    m[0] = KAPPA;
    m[1] = F_BELOW_SLOPE;
    let mut i = 0;
    while i < 19 {
        m[2 + i] = MASK_COEF[i];
        i += 1;
    }
    m
};

const CONTRAST: u32 = 1;
const UTILITY: u32 = 2;
const COEFFICIENTS: u32 = 4;
const CANDIDATE: u32 = 8;
const HIGHLIGHTS: u32 = 16;
const VERTICAL: u32 = 32;
const ACCUMULATE: u32 = 64;
const LUMA: u32 = 128;
const ADD: u32 = 256;
const SINGLE: u32 = 512;
const LAYERS: u32 = 1024;
const SAMPLES: usize = 60_000;
const GROUP: usize = 16;

/// Engine memory a program hands the runner, borrowed for the length of the call.
#[derive(Clone, Copy)]
pub enum Words<'a> {
    Float(&'a [f32]),
    Bits(&'a [u32]),
}

impl Words<'_> {
    pub fn len(&self) -> usize {
        match self {
            Words::Float(w) => w.len(),
            Words::Bits(w) => w.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<'a> From<&'a [f32]> for Words<'a> {
    fn from(w: &'a [f32]) -> Words<'a> {
        Words::Float(w)
    }
}

impl<'a> From<&'a [u32]> for Words<'a> {
    fn from(w: &'a [u32]) -> Words<'a> {
        Words::Bits(w)
    }
}

impl<'a> From<&'a [[f32; 3]]> for Words<'a> {
    fn from(w: &'a [[f32; 3]]) -> Words<'a> {
        Words::Float(w.as_flattened())
    }
}

impl<'a> From<&'a [[f32; 4]]> for Words<'a> {
    fn from(w: &'a [[f32; 4]]) -> Words<'a> {
        Words::Float(w.as_flattened())
    }
}

impl<'a> From<&'a [[f32; 2]]> for Words<'a> {
    fn from(w: &'a [[f32; 2]]) -> Words<'a> {
        Words::Float(w.as_flattened())
    }
}

pub struct Block<'a> {
    pub id: String,
    pub words: Words<'a>,
}

impl<'a> Block<'a> {
    fn of(id: impl Into<String>, data: impl Into<Words<'a>>) -> Block<'a> {
        Block { id: id.into(), words: data.into() }
    }
}

pub struct Buffer<'a> {
    pub name: String,
    pub words: usize,
    pub upload: Option<Block<'a>>,
    pub pack: bool,
}

pub struct Write<'a> {
    pub buffer: &'static str,
    pub offset: usize,
    pub block: Block<'a>,
}

pub struct Pass {
    pub entry: &'static str,
    pub params: Vec<u32>,
    pub bind: Vec<(u32, String)>,
    pub groups: [usize; 2],
}

/// Destination slice for a GPU buffer readback.
pub enum ReadInto<'a> {
    Float(&'a mut [f32]),
    Bytes(&'a mut [u8]),
}

impl ReadInto<'_> {
    pub fn byte_len(&self) -> usize {
        match self {
            ReadInto::Float(s) => s.len() * 4,
            ReadInto::Bytes(s) => s.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.byte_len() == 0
    }
}

/// A buffer read back into engine memory once the program has run.
pub struct Read<'a> {
    pub buffer: String,
    pub into: ReadInto<'a>,
}

pub struct Copy {
    pub from: String,
    pub to: &'static str,
    pub offset: usize,
}

/// A buffer the runner keeps between programs, named for its contents: a program that needs it fails unless the
/// buffer still holds `id`, and one that makes it marks it so once it has run.
pub struct Keep {
    pub buffer: &'static str,
    pub id: String,
    pub need: bool,
}

pub struct Made {
    pub buffer: String,
    pub id: String,
}

pub struct PresentTarget {
    pub buffer: String,
    pub width: u32,
    pub height: u32,
    pub row_stride_pixels: u32,
    pub id: u64,
}

#[derive(Default)]
pub struct Program<'a> {
    pub buffers: Vec<Buffer<'a>>,
    pub copies: Vec<Copy>,
    pub writes: Vec<Write<'a>>,
    pub clears: Vec<&'static str>,
    pub passes: Vec<Pass>,
    pub reads: Vec<Read<'a>>,
    pub keep: Vec<Keep>,
    pub present: Option<PresentTarget>,
    pub made: Vec<Made>,
}

impl<'a> Program<'a> {
    fn buffer(&mut self, name: &str, words: usize) {
        if let Some(existing) = self.buffers.iter_mut().find(|b| b.name == name && b.upload.is_none()) {
            existing.words = existing.words.max(words);
            return;
        }
        self.buffers.push(Buffer { name: name.to_string(), words, upload: None, pack: false });
    }

    fn upload(&mut self, name: String, data: impl Into<Words<'a>>, pack: bool) -> String {
        let block = Block::of(name.clone(), data);
        let words = if pack { block.words.len() / 3 * 4 } else { block.words.len() };
        self.buffers.push(Buffer { name: name.clone(), words, upload: Some(block), pack });
        name
    }

    // why: a scratch buffer lives from the first pass that binds it to the last (or to the readback); scratch whose
    // lives don't overlap share one slot, so a render holds a few frame-sized buffers instead of one per step.
    // Buffers filled by writes or copies are filled before any pass runs, so they keep their own
    fn alias(&mut self) {
        let end = self.passes.len();
        let pinned: Vec<&str> = self
            .writes
            .iter()
            .map(|w| w.buffer)
            .chain(self.clears.iter().copied())
            .chain(self.copies.iter().flat_map(|c| [c.to, c.from.as_str()]))
            .collect();
        let scratch = |name: &str| name.starts_with("tmp:") && !pinned.contains(&name);
        let mut lives: Vec<(String, usize, usize)> = Vec::new();
        let uses = self
            .passes
            .iter()
            .enumerate()
            .flat_map(|(k, p)| p.bind.iter().map(move |(_, n)| (n, k)))
            .chain(self.reads.iter().map(|r| (&r.buffer, end)))
            .chain(self.present.iter().map(|p| (&p.buffer, end)));
        for (name, at) in uses.filter(|(n, _)| scratch(n)) {
            match lives.iter_mut().find(|l| &l.0 == name) {
                Some(life) => life.2 = at,
                None => lives.push((name.clone(), at, at)),
            }
        }
        let words = |name: &str| self.buffers.iter().filter(|b| b.name == name && b.upload.is_none()).map(|b| b.words).max();
        let mut slots: Vec<(usize, usize)> = Vec::new();
        let mut renamed: Vec<(String, String)> = Vec::new();
        for (name, first, last) in &lives {
            let Some(need) = words(name) else { continue };
            let free = slots.iter().enumerate().filter(|(_, s)| s.0 < *first);
            let fit = free.clone().filter(|(_, s)| s.1 >= need).min_by_key(|(_, s)| s.1).or_else(|| free.max_by_key(|(_, s)| s.1)).map(|(k, _)| k);
            let k = fit.unwrap_or_else(|| {
                slots.push((0, 0));
                slots.len() - 1
            });
            slots[k] = (*last, slots[k].1.max(need));
            renamed.push((name.clone(), format!("tmp:slot{k}")));
        }
        let to = |name: &str| renamed.iter().find(|r| r.0 == name).map(|r| r.1.clone());
        self.buffers.retain(|b| to(&b.name).is_none() && !(scratch(&b.name) && b.upload.is_none()));
        self.buffers.extend(slots.iter().enumerate().map(|(k, s)| Buffer { name: format!("tmp:slot{k}"), words: s.1, upload: None, pack: false }));
        for (_, name) in self.passes.iter_mut().flat_map(|p| p.bind.iter_mut()) {
            if let Some(slot) = to(name) {
                *name = slot;
            }
        }
        for r in &mut self.reads {
            if let Some(slot) = to(&r.buffer) {
                r.buffer = slot;
            }
        }
        if let Some(p) = self.present.as_mut()
            && let Some(slot) = to(&p.buffer)
        {
            p.buffer = slot;
        }
    }

    fn run(mut self) -> bool {
        self.alias();
        bridge::run(self)
    }
}

#[derive(Clone, Copy)]
struct Frame<'a> {
    flags: u32,
    radius: u32,
    count: u32,
    src: Region,
    dst: Region,
    bounds: [u32; 4],
    taps: [u32; 4],
    aux: [u32; 4],
    scale: f32,
    dev: &'a Developer,
}

fn region(r: Region) -> [u32; 4] {
    [r.x as u32, r.y as u32, r.w as u32, r.h as u32]
}

fn rows(m: &[[f32; 3]; 3]) -> impl Iterator<Item = u32> + '_ {
    m.iter().flat_map(|r| [r[0].to_bits(), r[1].to_bits(), r[2].to_bits(), 0])
}

fn lut_words(lut: Option<&CubeLut>, offset: usize) -> [u32; 12] {
    let Some(l) = lut else { return [0; 12] };
    let [a, b, c] = l.min.map(f32::to_bits);
    let [d, e, f] = l.max.map(f32::to_bits);
    [l.size as u32, u32::from(l.unit), offset as u32, 0, a, b, c, 0, d, e, f, 0]
}

fn lut_offsets(dev: &Developer) -> [usize; 3] {
    let chain = &dev.chain;
    let utility = chain.utility.as_ref().map_or(0, |u| u.data.len());
    [0, utility, utility + chain.negative.data.len()]
}

impl Frame<'_> {
    fn words(&self) -> Vec<u32> {
        let chain = &self.dev.chain;
        let amount = self.dev.light.contrast;
        let slope = if amount != 0.0 { contrast_slope(amount) } else { 1.0 };
        let mut w = vec![0, self.flags, self.radius, self.count];
        for part in [region(self.src), region(self.dst), self.bounds, self.taps, self.aux] {
            w.extend(part);
        }
        w.extend([slope.to_bits(), self.scale.to_bits(), 0, 0]);
        w.extend(rows(&chain.to_awg));
        w.extend(rows(&chain.from_709));
        let [u, n, p] = lut_offsets(self.dev);
        w.extend(lut_words(chain.utility.as_deref(), u));
        w.extend(lut_words(Some(&chain.negative), n));
        w.extend(lut_words(Some(&chain.print), p));
        w
    }
}

fn groups(r: Region) -> [usize; 2] {
    [r.w.div_ceil(GROUP), r.h.div_ceil(GROUP)]
}

fn tap_words(taps: &[Tap]) -> impl Iterator<Item = u32> + '_ {
    taps.iter().flat_map(|t| [t.lo as u32, t.hi as u32, t.f.to_bits()])
}

const CONSTS: [f32; 10] = [GAIN_LOW, GAIN_HIGH, BEND2, BEND3, 0.01, CHROMA, KNEE_TAIL[0], KNEE_TAIL[1], KNEE_TAIL[2], KNEE_TAIL[3]];
const TRANSFER_AT: usize = 29068;
const DWG_AT: usize = 37069;
const MASK_AT: usize = 37087;
const BUCKETS: u32 = 4096;
const INDEX_WORDS: usize = 3 + 2 * BUCKETS as usize;
const DOMAIN_INDEX_AT: usize = 37108;
const BASE_INDEX_AT: usize = DOMAIN_INDEX_AT + INDEX_WORDS;
const TRANSFER_INDEX_AT: usize = BASE_INDEX_AT + INDEX_WORDS;
const TABLE_WORDS: usize = TRANSFER_INDEX_AT + INDEX_WORDS;

// why: the shader's binary searches (grain inverse, tone, halation untransfer) start from the bucket of u's bits: a
// header (the first positive entry, the shift, the bucket count) then per bucket the counts of entries in lower
// buckets and in this one or lower, between which the partition point of any u in it lies. The tables are sorted and
// the bucket grows with u, so the search ends where the whole one does
fn index(table: &[f32]) -> Vec<f32> {
    let base = table.iter().find(|v| **v > 0.0).map_or(0, |v| v.to_bits());
    let span = table[table.len() - 1].to_bits().saturating_sub(base);
    let shift = (0..32).find(|s| span >> s < BUCKETS).unwrap_or(31);
    let count = (span >> shift) + 1;
    let bucket = |v: f32| (if v == 0.0 { 0 } else { v.to_bits() }).max(base).saturating_sub(base) >> shift;
    let mut out = vec![f32::from_bits(base), shift as f32, count as f32];
    for b in 0..count {
        out.push(table.partition_point(|&t| bucket(t) < b) as f32);
        out.push(table.partition_point(|&t| bucket(t) <= b) as f32);
    }
    out
}

fn indexes() -> &'static [Vec<f32>; 3] {
    static INDEXES: std::sync::OnceLock<[Vec<f32>; 3]> = std::sync::OnceLock::new();
    INDEXES.get_or_init(|| [index(&DOMAIN), index(&BASE), index(&F_GRID)])
}

fn tables<'a>(program: &mut Program<'a>, dev: &'a Developer, scan: Option<&'a Scan>, weights: &'a [f32]) {
    program.buffer("tables", TABLE_WORDS + weights.len().max(1));
    let chain = &dev.chain;
    let mut put = |offset: usize, id: &str, data: &'a [f32]| program.writes.push(Write { buffer: "tables", offset, block: Block::of(id, data) });
    put(0, "log2", chain.log2);
    put(4097, "exp2", chain.exp2);
    if let Some(scan) = scan {
        put(8194, "scan", &scan.table[..]);
    }
    put(16387, "base", &BASE);
    put(17388, "tone", &TONE);
    put(18389, "consts", &CONSTS);
    put(18399, "knee", &KNEE);
    put(18720, "domain", &DOMAIN);
    put(24971, "cos", grain::cos_table());
    put(TRANSFER_AT, "transfer", &F_GRID);
    put(DWG_AT, "dwg", DWG.as_flattened());
    put(MASK_AT, "mask", &MASK);
    let [domain, base, transfer] = indexes();
    put(DOMAIN_INDEX_AT, "domain index", domain);
    put(BASE_INDEX_AT, "base index", base);
    put(TRANSFER_INDEX_AT, "transfer index", transfer);
    if !weights.is_empty() {
        put(TABLE_WORDS, "weights", weights);
    }
}

fn luts<'a>(program: &mut Program<'a>, dev: &'a Developer) -> String {
    let chain = &dev.chain;
    let [u, n, p] = lut_offsets(dev);
    let mut parts: Vec<(&CubeLut, usize)> = vec![(&chain.negative, n), (&chain.print, p)];
    if let Some(utility) = chain.utility.as_deref() {
        parts.push((utility, u));
    }
    let total = p + chain.print.data.len();
    program.buffer("tmp:luts", total * 4);
    for (lut, offset) in parts {
        let name = program.upload(format!("lut:{}", lut.id), &lut.data[..], true);
        program.copies.push(Copy { from: name, to: "tmp:luts", offset: offset * 4 });
    }
    "tmp:luts".to_string()
}

fn scene_name(scene: &Scene) -> String {
    format!("scene:{}", scene.id)
}

// why: a scene or texture on the GPU is freed with the engine object that names it, so the GPU holds only the
// frames the engine still caches
pub(crate) fn forget_scene(id: u64) {
    bridge::forget(&format!("scene:{id}"));
    bridge::forget(&mask_name(id));
}

fn mask_name(scene: u64) -> String {
    format!("mask:{scene}")
}

/// A mask's alpha drawn over a finished sRGB frame as LightCraft's `visualize::mask_view` draws it: `alpha` is the
/// plane of the scene `scene` (its contents named by `content`), `plane` its size and `at` where the frame's first
/// pixel falls in it; `gain` scales the alpha as the mask's amount does.
pub(crate) struct MaskOverlay<'a> {
    pub(crate) scene: u64,
    pub(crate) content: String,
    pub(crate) alpha: &'a [f32],
    pub(crate) plane: Size,
    pub(crate) at: (usize, usize),
    pub(crate) gain: f32,
    pub(crate) view: MaskView,
    pub(crate) color: [u8; 3],
    pub(crate) opacity: u8,
}

impl<'a> MaskOverlay<'a> {
    fn view_code(&self) -> u32 {
        match self.view {
            MaskView::Color => 0,
            MaskView::ColorOnBw => 1,
            MaskView::ImageOnBlack => 2,
            MaskView::ImageOnWhite => 3,
            MaskView::WhiteOnBlack => 4,
            MaskView::Contour => 5,
        }
    }

    fn push_pass(&self, program: &mut Program<'a>, srgb_buf: &str, w: usize, h: usize, row_stride: usize) {
        let holder = mask_name(self.scene);
        program.buffers.push(Buffer { name: holder.clone(), words: self.alpha.len(), upload: Some(Block::of(self.content.clone(), self.alpha)), pack: false });
        let [r, g, b] = self.color.map(u32::from);
        let params = DarkroomParams {
            bounds: [row_stride as u32, self.plane.w as u32, self.plane.h as u32, self.view_code()],
            aux: [self.at.0 as u32, self.at.1 as u32, r | (g << 8) | (b << 16), u32::from(self.opacity.min(100))],
            slope: [self.gain.to_bits(), 0, 0, 0],
            ..DarkroomParams::base(local(w, h), local(w, h))
        }
        .words();
        program.passes.push(Pass { entry: "maskOverlaySrgb8", params, bind: vec![(2, srgb_buf.into()), (6, holder)], groups: groups(local(w, h)) });
    }
}

pub(crate) fn forget_lut(id: u64) {
    bridge::forget(&format!("lut:{id}"));
}

pub(crate) fn forget_texture(id: u64) {
    bridge::forget(&format!("tex:{id}"));
}

pub(crate) fn forget_depth(id: u64) {
    bridge::forget(&format!("phys:dscene:{id}"));
    bridge::forget(&format!("phys:dprint:{id}"));
}

pub(crate) fn forget_bloom(id: u64) {
    bridge::forget(&format!("phys:bloom:{id}"));
}

pub fn prefetch(scene: &Scene) {
    bridge::upload(Block::of(scene_name(scene), &scene.rgb[..]));
}

struct Plan<'a> {
    frame: Size,
    region: Region,
    out: Region,
    texture: Option<TextureParams>,
    dust: &'a [u32],
}

#[derive(Clone, Copy)]
struct Blur {
    level: usize,
    at: u32,
    radius: u32,
    down: u32,
    down_radius: u32,
    up: u32,
}

struct HalationAt {
    octaves: [Blur; 3],
    mask: Option<Blur>,
    weights: u32,
    total: u32,
    reach: usize,
}

#[derive(Default)]
struct Weights {
    data: Vec<f32>,
    blur: usize,
    defocus: [u32; 2],
    soft: [u32; 2],
    kernel: u32,
    layers: u32,
    mix: u32,
    grain: Option<(GrainParams, Grain)>,
    halation: Option<HalationAt>,
}

impl Weights {
    fn new(dev: &Developer, frame: Size) -> Weights {
        let Some(p) = dev.texture else { return Weights::default() };
        let data = texture::blur_weights(frame, &p);
        let mut w = Weights { blur: data.len(), data, ..Weights::default() };
        if let Some(h) = texture::halation_of(frame, &p) {
            let blur = |o: &halation::Octave, w: &mut Weights| {
                let kernel = w.at();
                w.data.extend(&o.kernel);
                let down = w.at();
                w.data.extend(&o.down);
                let up = w.at();
                w.data.extend(&o.up);
                Blur { level: o.level, at: kernel, radius: (o.kernel.len() / 2) as u32, down, down_radius: (o.down.len() / 2) as u32, up }
            };
            let octaves = [blur(&h.octaves[0], &mut w), blur(&h.octaves[1], &mut w), blur(&h.octaves[2], &mut w)];
            let mask = h.mask.as_ref().map(|m| blur(m, &mut w));
            let weights = w.at();
            w.data.extend(h.weights.as_flattened());
            let total = w.at();
            w.data.extend((0..3).map(|j| h.weights[0][j] + h.weights[1][j] + h.weights[2][j]));
            // halation::Headroom, after the totals: on, knee, span, range, most
            let r = h.headroom;
            w.data.extend([f32::from(u8::from(r.is_some())), r.map_or(0.0, |r| r.knee), r.map_or(1.0, |r| r.span), r.map_or(1.0, |r| r.range), r.map_or(0.0, |r| r.most)]);
            w.halation = Some(HalationAt { octaves, mask, weights, total, reach: h.reach() });
        }
        let Some(g) = p.grain else { return w };
        let defocus = grain::defocus_weights(frame, &g);
        w.defocus = [w.at(), (defocus.len() / 2) as u32];
        w.data.extend(defocus);
        if g.grains() {
            w.add_grain(frame, g);
        }
        w
    }

    fn finished(dev: &Developer, frame: Size) -> Weights {
        let mut w = Weights::default();
        if let Some(g) = dev.grain {
            w.add_grain(frame, g);
        }
        w
    }

    fn at(&self) -> u32 {
        (TABLE_WORDS + self.data.len()) as u32
    }

    fn add_grain(&mut self, frame: Size, g: GrainParams) {
        let grain = Grain::new(frame, &g);
        self.soft = [self.at(), (grain.shared.soft.len() / 2) as u32];
        self.data.extend(&grain.shared.soft);
        self.kernel = self.at();
        self.data.extend(grain.shared.kernel.words());
        if let Some(layers) = &grain.layers {
            self.layers = self.at();
            self.data.extend(layers.kernel.words());
        }
        self.mix = self.at();
        self.data.extend(grain.mix.words());
        self.grain = Some((g, grain));
    }
}

fn local(w: usize, h: usize) -> Region {
    Region { x: 0, y: 0, w, h }
}

const KEPT: &str = "keep:detail";

#[allow(clippy::too_many_arguments)]
fn texture_passes<'a>(program: &mut Program<'a>, dev: &Developer, plan: &Plan<'a>, code: &str, tex: &str, taps: &'a [u32], weights: &Weights, keep: Option<(String, bool)>) {
    let Some(p) = plan.texture else { return };
    let frame = plan.frame;
    let (region, out) = (plan.region, plan.out);
    let rd = weights.defocus[1] as usize;
    let after = p.grain.is_some() && (rd > 0 || weights.grain.is_some());
    let wide = if after { out.grown(rd, frame) } else { out };
    let detailed = if !after { tex } else if keep.is_some() { KEPT } else { "tmp:detail" };
    let base = base_frame(dev, plan);
    if let Some((id, need)) = keep.filter(|_| after) {
        program.keep.push(Keep { buffer: KEPT, id, need });
        if need {
            program.buffer(detailed, wide.w * wide.h * 3);
            let focused = if rd == 0 { detailed } else { defocus_passes(program, base, weights, wide, out, detailed, tex) };
            grain_passes(program, base, weights, frame, out, focused, tex);
            return;
        }
    }
    let n = region.w * region.h;
    // why: the blur's second pass writes the luma plane as it goes, and the dust pass the luma of the pixels it marks,
    // instead of a pass reading the frame again
    let blurred = weights.blur > 0;
    program.buffer("tmp:luma", n);
    if blurred {
        program.buffer("tmp:blur", n * 3);
        let radius = (weights.blur / 2) as u32;
        program.passes.push(Pass { entry: "blurVertical", params: Frame { radius, ..base }.words(), bind: vec![(1, code.into()), (2, "tmp:blur".into()), (4, "tables".into())], groups: groups(region) });
        let bind = vec![(1, "tmp:blur".into()), (2, code.into()), (4, "tables".into()), (7, "tmp:luma".into())];
        program.passes.push(Pass { entry: "blurHorizontal", params: Frame { radius, flags: LUMA, ..base }.words(), bind, groups: groups(region) });
    }
    if !plan.dust.is_empty() {
        let count = plan.dust.len() / 2;
        program.buffer("tmp:dust", plan.dust.len());
        program.writes.push(Write { buffer: "tmp:dust", offset: 0, block: Block::of("dust", plan.dust) });
        let mut bind = vec![(5, "tmp:dust".into()), (2, code.into())];
        let flags = if blurred {
            bind.push((7, "tmp:luma".into()));
            LUMA
        } else {
            0
        };
        program.passes.push(Pass { entry: "dust", params: Frame { count: count as u32, flags, ..base }.words(), bind, groups: [count.div_ceil(256), 1] });
    }
    if !blurred {
        program.passes.push(Pass { entry: "lumaPlane", params: base.words(), bind: vec![(1, code.into()), (7, "tmp:luma".into())], groups: groups(region) });
    }
    let guide = Guide::new(frame);
    let reach = weights.halation.as_ref().map_or(0, |h| h.reach);
    let hwide = wide.grown(reach, frame);
    let (reduced, _) = guide.reach(hwide);
    let rn = reduced.w * reduced.h * 2;
    for name in ["tmp:moments", "tmp:box", "tmp:coefficients", "tmp:smooth"] {
        program.buffer(name, rn);
    }
    let (dx, dy, ux) = (0u32, guide.down_x.len() as u32, (guide.down_x.len() + guide.down_y.len()) as u32);
    let uy = ux + guide.up_x.len() as u32;
    program.buffer("tmp:taps", taps.len());
    program.writes.push(Write { buffer: "tmp:taps", offset: 0, block: Block::of("taps", taps) });
    let rb = [guide.reduced.w as u32, guide.reduced.h as u32, 0, 0];
    let reduce = Frame { src: region, dst: reduced, taps: [dx, dy, ux, uy], ..base };
    program.passes.push(Pass { entry: "reduce", params: reduce.words(), bind: vec![(6, "tmp:luma".into()), (5, "tmp:taps".into()), (9, "tmp:moments".into())], groups: groups(reduced) });
    let boxed = |flags: u32| Frame { flags, radius: guide.radius as u32, src: reduced, dst: reduced, bounds: rb, ..base }.words();
    let mut box_pass = |entry: &'static str, flags: u32, from: &str, to: &str| {
        program.passes.push(Pass { entry, params: boxed(flags), bind: vec![(8, from.into()), (9, to.into()), (4, "tables".into())], groups: groups(reduced) });
    };
    box_pass("boxVertical", 0, "tmp:moments", "tmp:box");
    box_pass("boxHorizontal", COEFFICIENTS, "tmp:box", "tmp:coefficients");
    box_pass("boxVertical", 0, "tmp:coefficients", "tmp:box");
    box_pass("boxHorizontal", 0, "tmp:box", "tmp:smooth");
    if after {
        program.buffer(detailed, wide.w * wide.h * 3);
    }
    let target = if weights.halation.is_some() { "tmp:cand" } else { detailed };
    if weights.halation.is_some() {
        program.buffer(target, hwide.w * hwide.h * 3);
    }
    let flags = if weights.halation.is_some() { CANDIDATE } else { 0 };
    let detail = Frame { flags, src: region, dst: hwide, taps: [dx, dy, ux, uy], aux: region_words(reduced), ..base };
    program.passes.push(Pass {
        entry: "detail",
        params: detail.words(),
        bind: vec![(1, code.into()), (6, "tmp:luma".into()), (8, "tmp:smooth".into()), (5, "tmp:taps".into()), (4, "tables".into()), (2, target.into())],
        groups: groups(hwide),
    });
    halation_passes(program, base, weights, frame, wide, hwide, detailed);
    if !after {
        return;
    }
    let focused = if rd == 0 { detailed } else { defocus_passes(program, base, weights, wide, out, detailed, tex) };
    grain_passes(program, base, weights, frame, out, focused, tex);
}

fn base_frame<'a>(dev: &'a Developer, plan: &Plan) -> Frame<'a> {
    let (region, frame) = (plan.region, plan.frame);
    Frame { flags: 0, radius: 0, count: 0, src: region, dst: region, bounds: [frame.w as u32, frame.h as u32, 0, 0], taps: [0; 4], aux: [0; 4], scale: 0.0, dev }
}

type Grid = (Span, Span);

fn grid_words((x, y): Grid) -> [u32; 4] {
    [x.lo as u32, y.lo as u32, x.len() as u32, y.len() as u32]
}

fn grid_groups((x, y): Grid) -> [usize; 2] {
    [x.len().div_ceil(GROUP), y.len().div_ceil(GROUP)]
}

struct Planner<'a, 'p> {
    program: &'a mut Program<'p>,
    base: Frame<'a>,
    next: usize,
    weights: &'a [f32],
    single: bool,
    reduced: Vec<(String, Blur, (String, Grid))>,
}

// an octave's sum so far (halation::apply's add_into): the octave's weights and the running sum, if any
type Sum<'s> = (u32, Option<&'s (String, Grid)>);

impl Planner<'_, '_> {
    fn name(&mut self) -> String {
        self.next += 1;
        format!("tmp:hp{}", self.next)
    }

    // why: one axis of the decimation, the level blur or the interpolation, with the spans halation::apply gives the
    // same step; `scale` is the octave's decimation factor. An octave's last axis also weighs its samples into the
    // running sum over the samples both hold, as halation::apply's add_into, rather than in a pass of its own; the
    // highlight mask (`single`) holds one channel
    #[allow(clippy::too_many_arguments)]
    fn axis(&mut self, entry: &'static str, from: &(String, Grid), to: Grid, vertical: bool, at: u32, radius: u32, scale: usize, sum: Option<Sum>) -> (String, Grid) {
        let name = self.name();
        let acc = sum.and_then(|s| s.1);
        let to = acc.map_or(to, |a| (to.0.meet(a.1.0), to.1.meet(a.1.1)));
        let channels = if self.single { 1 } else { 3 };
        self.program.buffer(&name, to.0.len() * to.1.len() * channels);
        let mut flags = if vertical { VERTICAL } else { 0 };
        flags |= if self.single { SINGLE } else { 0 } | if sum.is_some() { ADD } else { 0 } | if acc.is_some() { ACCUMULATE } else { 0 };
        let src = from.1;
        let aux = [0, 0, at, sum.map_or(0, |s| s.0)];
        let taps = acc.map_or([0; 4], |a| grid_words(a.1));
        let frame = Frame { flags, radius, count: scale as u32, src: region_of(src), dst: region_of(to), bounds: [src.0.n as u32, src.1.n as u32, 0, 0], taps, aux, ..self.base };
        let mut bind = if self.single { vec![(6, from.0.clone()), (7, name.clone())] } else { vec![(1, from.0.clone()), (2, name.clone())] };
        bind.push((4, "tables".into()));
        if let Some(a) = acc {
            bind.push((6, a.0.clone()));
        }
        self.program.passes.push(Pass { entry, params: frame.words(), bind, groups: grid_groups(to) });
        (name, to)
    }

    fn taps(&self, at: u32, radius: u32) -> &[f32] {
        let at = at as usize - TABLE_WORDS;
        &self.weights[at..at + 2 * radius as usize + 1]
    }

    // why: octaves on one level decimate their source with the same taps, so the level is made once
    fn reduce(&mut self, from: &(String, Grid), b: &Blur) -> (String, Grid) {
        let same = |r: &&(String, Blur, (String, Grid))| r.0 == from.0 && r.1.level == b.level && r.1.down_radius == b.down_radius && self.taps(r.1.down, r.1.down_radius) == self.taps(b.down, b.down_radius);
        if let Some(r) = self.reduced.iter().find(same) {
            return r.2.clone();
        }
        let (s, r) = (1 << b.level, b.down_radius as usize);
        let across = self.axis("pyramidReduce", from, (from.1.0.down(s, r), from.1.1), false, b.down, b.down_radius, s, None);
        let level = self.axis("pyramidReduce", &across, (across.1.0, across.1.1.down(s, r)), true, b.down, b.down_radius, s, None);
        self.reduced.push((from.0.clone(), *b, level.clone()));
        level
    }

    fn blur(&mut self, from: &(String, Grid), b: &Blur, sum: Option<Sum>) -> (String, Grid) {
        let r = b.radius as usize;
        let across = self.axis("pyramidBlur", from, (from.1.0.blur(r), from.1.1), false, b.at, b.radius, 1, None);
        self.axis("pyramidBlur", &across, (across.1.0, across.1.1.blur(r)), true, b.at, b.radius, 1, sum)
    }

    fn expand(&mut self, from: &(String, Grid), b: &Blur, frame: Size, sum: Option<Sum>) -> (String, Grid) {
        let s = 1 << b.level;
        let across = self.axis("pyramidExpand", from, (from.1.0.up(s, frame.w), from.1.1), false, b.up, 0, s, None);
        self.axis("pyramidExpand", &across, (across.1.0, across.1.1.up(s, frame.h)), true, b.up, 0, s, sum)
    }

    // why: the same steps as halation::Octave::blurred
    fn octave(&mut self, from: &(String, Grid), b: &Blur, frame: Size, sum: Option<Sum>) -> (String, Grid) {
        if b.level == 0 {
            return self.blur(from, b, sum);
        }
        let level = self.reduce(from, b);
        let level = self.blur(&level, b, None);
        self.expand(&level, b, frame, sum)
    }
}

fn region_of((x, y): Grid) -> Region {
    Region { x: x.lo, y: y.lo, w: x.len(), h: y.len() }
}

// why: the same steps, spans and summation order as halation::apply, so the GPU's halation matches the CPU's bit
// for bit
fn halation_passes(program: &mut Program, base: Frame, weights: &Weights, frame: Size, wide: Region, hwide: Region, to: &str) {
    let Some(h) = &weights.halation else { return };
    let highlights = h.mask.is_some();
    let flags = if highlights { HIGHLIGHTS } else { 0 };
    let span = |lo: usize, len: usize, n: usize| Span { lo, hi: lo + len, n };
    let start: Grid = (span(hwide.x, hwide.w, frame.w), span(hwide.y, hwide.h, frame.h));
    program.buffer("tmp:hu", hwide.w * hwide.h * 3);
    let mut layers = vec![(1, "tmp:cand".to_string()), (2, "tmp:hu".to_string()), (4, "tables".to_string())];
    if highlights {
        program.buffer("tmp:hm", hwide.w * hwide.h);
        layers.push((7, "tmp:hm".into()));
    }
    program.passes.push(Pass { entry: "halationLayers", params: Frame { flags, src: hwide, dst: hwide, count: h.total, ..base }.words(), bind: layers, groups: groups(hwide) });
    let mut plan = Planner { program, base, next: 0, weights: &weights.data, single: false, reduced: Vec::new() };
    let mut sum: Option<(String, Grid)> = None;
    for (k, o) in h.octaves.iter().enumerate() {
        sum = Some(plan.octave(&("tmp:hu".to_string(), start), o, frame, Some((h.weights + 3 * k as u32, sum.as_ref()))));
    }
    let Some(sum) = sum else { return };
    plan.single = true;
    let mask = h.mask.as_ref().map(|o| plan.octave(&("tmp:hm".to_string(), start), o, frame, None));
    let combine = Frame {
        flags,
        src: hwide,
        dst: wide,
        aux: grid_words(sum.1),
        taps: mask.as_ref().map_or([0; 4], |m| grid_words(m.1)),
        count: h.total,
        ..base
    };
    let mut bind = vec![(1, sum.0.clone()), (6, "tmp:hu".to_string()), (2, to.to_string()), (4, "tables".to_string())];
    if let Some(m) = &mask {
        bind.push((5, m.0.clone()));
    }
    plan.program.passes.push(Pass { entry: "pyramidCombine", params: combine.words(), bind, groups: groups(wide) });
}

fn defocus_passes<'a>(program: &mut Program, base: Frame, weights: &Weights, wide: Region, out: Region, detailed: &str, tex: &'a str) -> &'a str {
    let band = Region { x: wide.x, y: out.y, w: wide.w, h: out.h };
    program.buffer("tmp:band", band.w * band.h * 3);
    let target = if weights.grain.is_some() { "tmp:focus" } else { tex };
    if weights.grain.is_some() {
        program.buffer(target, out.w * out.h * 3);
    }
    let [at, radius] = weights.defocus;
    let aux = [0, 0, at, 0];
    let vertical = Frame { src: wide, dst: band, radius, aux, ..base };
    program.passes.push(Pass { entry: "defocusVertical", params: vertical.words(), bind: vec![(1, detailed.into()), (2, "tmp:band".into()), (4, "tables".into())], groups: groups(band) });
    let horizontal = Frame { src: band, dst: out, radius, aux, ..base };
    program.passes.push(Pass { entry: "defocusHorizontal", params: horizontal.words(), bind: vec![(1, "tmp:band".into()), (2, target.into()), (4, "tables".into())], groups: groups(out) });
    target
}

fn pass(program: &mut Program, entry: &'static str, frame: Frame, bind: Vec<(u32, String)>) {
    let groups = groups(frame.dst);
    program.passes.push(Pass { entry, params: frame.words(), bind, groups });
}

fn tables_bound() -> (u32, String) {
    (4, "tables".to_string())
}

fn grain_passes(program: &mut Program, base: Frame, weights: &Weights, frame: Size, out: Region, code: &str, tex: &str) {
    if let Some((apply, fields)) = field_passes(program, base, weights, frame, out) {
        pass(program, "grainApply", apply, vec![(6, fields), (1, code.into()), (2, tex.into()), tables_bound()]);
    }
}

const GRAIN_TILED_MAX_RADIUS: usize = 16;
const MTF_TILED_MAX_RADIUS: usize = 16;

fn field_passes<'a>(program: &mut Program, base: Frame<'a>, weights: &Weights, frame: Size, out: Region) -> Option<(Frame<'a>, String)> {
    let (g, grain) = weights.grain.as_ref()?;
    let rs = grain.shared.soft.len() / 2;
    let m = grain.layers.as_ref().map_or(grain.shared.margin, |l| l.margin.max(grain.shared.margin));
    let (nw, nh, vh, zw) = (out.w + 2 * m, out.h + 2 * m, out.h + 2 * rs, out.w + 2 * rs);
    let planes = if grain.layers.is_some() { 4 } else { 1 };
    let needs_fallback = grain.shared.kernel.radius > GRAIN_TILED_MAX_RADIUS
        || grain.layers.as_ref().is_some_and(|l| l.kernel.radius > GRAIN_TILED_MAX_RADIUS);
    if needs_fallback {
        program.buffer("tmp:noise", nw * nh);
        program.buffer("tmp:columns", nw * vh * 3);
    }
    program.buffer("tmp:field", zw * vh * planes);
    if rs > 0 {
        program.buffer("tmp:soft", zw * out.h * planes);
    }
    let mut field = |field: &Field, kernel: u32, seed: u32, plane: usize| {
        let (m, r) = (field.margin, field.kernel.radius as u32);
        let [ox, oy] = field.origin(frame, out);
        let aux = [0, (plane * zw * vh) as u32, kernel, 0];
        if field.kernel.radius <= GRAIN_TILED_MAX_RADIUS {
            let tiled = Frame {
                dst: local(zw, vh),
                radius: r,
                count: seed,
                taps: [ox as u32, oy as u32, 0, 0],
                aux,
                ..base
            };
            program.passes.push(Pass {
                entry: "grainFieldTiled",
                params: tiled.words(),
                bind: vec![(7, "tmp:field".into()), tables_bound()],
                groups: [zw.div_ceil(16), vh.div_ceil(16)],
            });
            return;
        }
        let (nw, nh) = (out.w + 2 * m, out.h + 2 * m);
        pass(program, "grainNoise", Frame { dst: local(nw, nh), count: seed, aux: [ox as u32, oy as u32, 0, 0], ..base }, vec![(7, "tmp:noise".into()), tables_bound()]);
        pass(program, "grainVertical", Frame { src: local(nw, nh), dst: local(nw, vh), radius: r, aux, ..base }, vec![(6, "tmp:noise".into()), (2, "tmp:columns".into()), tables_bound()]);
        pass(program, "grainHorizontal", Frame { src: local(nw, vh), dst: local(zw, vh), radius: r, aux, ..base }, vec![(1, "tmp:columns".into()), (7, "tmp:field".into()), tables_bound()]);
    };
    field(&grain.shared, weights.kernel, g.seed, 0);
    if let Some(layers) = &grain.layers {
        for (k, seed) in Grain::layer_seeds(g.seed).into_iter().enumerate() {
            field(layers, weights.layers, seed, k + 1);
        }
    }
    let smooth = if rs > 0 { "tmp:soft" } else { "tmp:field" };
    if rs > 0 {
        for plane in 0..planes {
            let aux = [(plane * zw * vh) as u32, (plane * zw * out.h) as u32, weights.soft[0], 0];
            let soft = Frame { src: local(zw, vh), dst: local(zw, out.h), radius: rs as u32, aux, ..base };
            pass(program, "softVertical", soft, vec![(6, "tmp:field".into()), (7, "tmp:soft".into()), tables_bound()]);
        }
    }
    let flags = if grain.layers.is_some() { LAYERS } else { 0 };
    let aux = [0, 0, weights.soft[0], weights.mix];
    let apply = Frame { flags, src: local(zw, out.h), dst: local(out.w, out.h), radius: rs as u32, count: (zw * out.h) as u32, aux, scale: g.scale(), ..base };
    Some((apply, smooth.to_string()))
}

fn region_words(r: Region) -> [u32; 4] {
    region(r)
}

fn sample_pass<'a>(program: &mut Program<'a>, dev: &Developer, tex: &str, luts: &str, textured: Region, out: &'a mut [f32]) {
    let len = textured.w * textured.h;
    let step = (len / SAMPLES).max(1);
    let count = len.div_ceil(step);
    program.buffer("tmp:samples", count);
    let frame = Frame { flags: 0, radius: 0, count: count as u32, src: textured, dst: textured, bounds: [0; 4], taps: [0; 4], aux: [step as u32, 0, 0, 0], scale: 0.0, dev };
    program.passes.push(Pass {
        entry: "samples",
        params: frame.words(),
        bind: vec![(1, tex.into()), (3, luts.into()), (7, "tmp:samples".into())],
        groups: [count.div_ceil(256), 1],
    });
    program.reads.push(Read { buffer: "tmp:samples".into(), into: ReadInto::Float(out) });
}

fn sample_count(r: Region) -> usize {
    let len = r.w * r.h;
    len.div_ceil((len / SAMPLES).max(1))
}

// what the image before the grain (the detail and halation over the frame grown by the defocus) depends on
fn kept_key(dev: &Developer, scene: &Scene, out: Region, weights: &Weights) -> Option<String> {
    let p = dev.texture?;
    let rd = weights.defocus[1] as usize;
    (p.grain.is_some() && (rd > 0 || weights.grain.is_some())).then(|| {
        let utility = dev.chain.utility.as_ref().map(|u| u.id);
        format!("{}:{:?}:{}:{:?}:{:?}:{utility:?}:{}", scene.id, out.grown(rd, scene.frame), p.film_blur, p.dust, p.halation, dev.light.contrast)
    })
}

struct KeptKeys {
    epoch: u64,
    film: u64,
    darkroom: [u64; 5],
    grain: [u64; 5],
    optics: [u64; 5],
}

static KEPT_KEYS: std::sync::Mutex<KeptKeys> = std::sync::Mutex::new(KeptKeys {
    epoch: 0,
    film: 0,
    darkroom: [0; 5],
    grain: [0; 5],
    optics: [0; 5],
});

fn key_hash(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish().max(1)
}

// why: a grain slider changes only the grain, so the image before it stays on the GPU under a key of all it depends
// on, and a run with the same key grains it again instead of redoing the frame; a run the runner can't serve (the
// image was trimmed or another frame took the buffer) is redone in full
pub fn textured(dev: &Developer, scene: &Scene, out: Region, lumas: bool) -> Option<(Textured, Option<Vec<f32>>)> {
    let region = scene.region;
    if region.w * region.h == 0 || scene.rgb.len() != region.w * region.h {
        return None;
    }
    let weights = Weights::new(dev, scene.frame);
    let key = lumas.then(|| kept_key(dev, scene, out, &weights)).flatten();
    let held = key.as_deref().map(key_hash);
    let (start_epoch, film_hit) = {
        let kept = KEPT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
        (kept.epoch, held.is_some() && held == Some(kept.film))
    };
    if let Some(key) = key.clone().filter(|_| film_hit)
        && let Some(done) = texture_run(dev, scene, out, lumas, &weights, Some((key, true)))
    {
        return Some(done);
    }
    let done = texture_run(dev, scene, out, lumas, &weights, key.map(|k| (k, false)))?;
    if let Some(h) = held {
        let mut kept = KEPT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
        if kept.epoch == start_epoch {
            kept.film = h;
        }
    }
    Some(done)
}

fn texture_run(dev: &Developer, scene: &Scene, out: Region, lumas: bool, weights: &Weights, keep: Option<(String, bool)>) -> Option<(Textured, Option<Vec<f32>>)> {
    let region = scene.region;
    let reuse = keep.as_ref().is_some_and(|k| k.1);
    let dust: Vec<u32> = match dev.texture.and_then(|p| p.dust) {
        Some(d) if !reuse => dust::strength(scene.frame, region, &d).into_iter().flat_map(|(k, s)| [k as u32, s.to_bits()]).collect(),
        _ => Vec::new(),
    };
    let plan = Plan { frame: scene.frame, region, out, texture: dev.texture, dust: &dust };
    let mut program = Program::default();
    tables(&mut program, dev, None, &weights.data);
    let luts = luts(&mut program, dev);
    let id = next_id();
    let tex = format!("tex:{id}");
    let code = if dev.texture.is_some() { "tmp:code".to_string() } else { tex.clone() };
    if dev.texture.is_some() {
        program.buffer(&tex, out.w * out.h * 3);
    }
    let mut samples = vec![0.0f32; if lumas { sample_count(out) } else { 0 }];
    let done = |samples: Vec<f32>| (Textured { id, region: out, rgb: Vec::new(), gpu: true, lumas: None, frame: scene.frame }, lumas.then_some(samples));
    if reuse {
        texture_passes(&mut program, dev, &plan, &code, &tex, &[], weights, keep);
        sample_pass(&mut program, dev, &tex, &luts, out, &mut samples);
        return program.run().then(|| done(samples));
    }
    let scene_buffer = program.upload(scene_name(scene), &scene.rgb[..], false);
    program.buffer(&code, region.w * region.h * 3);
    let mut flags = 0;
    if dev.light.contrast != 0.0 {
        flags |= CONTRAST;
    }
    if dev.chain.utility.is_some() {
        flags |= UTILITY;
    }
    let base = Frame { flags, radius: 0, count: 0, src: region, dst: region, bounds: [scene.frame.w as u32, scene.frame.h as u32, 0, 0], taps: [0; 4], aux: [0; 4], scale: 0.0, dev };
    let bind = vec![(1, scene_buffer), (2, code.clone()), (3, luts.clone()), (4, "tables".into())];
    program.passes.push(Pass { entry: "code", params: base.words(), bind, groups: groups(region) });
    let taps: Vec<u32> = match dev.texture {
        Some(_) => {
            let g = Guide::new(scene.frame);
            [&g.down_x, &g.down_y, &g.up_x, &g.up_y].into_iter().flat_map(|t| tap_words(t).collect::<Vec<_>>()).collect()
        }
        None => Vec::new(),
    };
    texture_passes(&mut program, dev, &plan, &code, &tex, &taps, weights, keep);
    if lumas {
        sample_pass(&mut program, dev, &tex, &luts, out, &mut samples);
    }
    program.run().then(|| done(samples))
}

pub fn lumas(dev: &Developer, textured: &Textured) -> Option<Vec<f32>> {
    if !textured.gpu {
        return None;
    }
    let mut program = Program::default();
    tables(&mut program, dev, None, &[]);
    let luts = luts(&mut program, dev);
    let mut samples = vec![0.0f32; sample_count(textured.region)];
    sample_pass(&mut program, dev, &format!("tex:{}", textured.id), &luts, textured.region, &mut samples);
    program.run().then_some(samples)
}

pub fn finish(dev: &Developer, textured: &Textured, scan: &Scan) -> Option<Toned> {
    if !textured.gpu {
        return None;
    }
    let r = textured.region;
    let mut rgb = vec![[0.0f32; 3]; r.w * r.h];
    finish_into(dev, textured, scan, &mut rgb).then_some(Toned { region: r, rgb, masks: None, part: false })
}

/// [`finish`] read back straight into `out` (the region's pixels, row by row).
pub fn finish_into(dev: &Developer, textured: &Textured, scan: &Scan, out: &mut [[f32; 3]]) -> bool {
    let r = textured.region;
    if !textured.gpu || out.len() != r.w * r.h {
        return false;
    }
    let weights = Weights::finished(dev, textured.frame);
    let mut program = Program::default();
    tables(&mut program, dev, Some(scan), &weights.data);
    let luts = luts(&mut program, dev);
    program.buffer("tmp:toned", r.w * r.h * 3);
    let base = Frame { flags: 0, radius: 0, count: 0, src: r, dst: r, bounds: [0; 4], taps: [0; 4], aux: [0; 4], scale: 0.0, dev };
    let mut bind = vec![(1, format!("tex:{}", textured.id)), (3, luts), tables_bound(), (2, "tmp:toned".into())];
    let (entry, frame) = match field_passes(&mut program, base, &weights, textured.frame, r) {
        Some((grained, fields)) => {
            bind.push((6, fields));
            ("finishGrain", grained)
        }
        None => ("finish", base),
    };
    pass(&mut program, entry, frame, bind);
    program.reads.push(Read { buffer: "tmp:toned".into(), into: ReadInto::Float(out.as_flattened_mut()) });
    program.run()
}

fn srgb_lut_pack() -> &'static [f32] {
    static PACK: std::sync::OnceLock<Vec<f32>> = std::sync::OnceLock::new();
    PACK.get_or_init(|| {
        let to_out = lightcraft_engine::pipeline::OutputSpace::Srgb.from_working();
        let out_luma = lightcraft_engine::pipeline::OutputSpace::Srgb.luma();
        let srgb_lut = lightcraft_engine::pipeline::finish::srgb_lut();
        let mut out = vec![0.0f32; dark_pack::FINISH_HEADER_WORDS + srgb_lut.len()];
        for r in 0..3 {
            for c in 0..3 {
                out[136 + 3 * r + c] = to_out[r][c];
            }
        }
        out[145..148].copy_from_slice(&out_luma);
        out[148] = f32::from_bits(dark_pack::FINISH_HEADER_WORDS as u32);
        out[dark_pack::FINISH_HEADER_WORDS..].copy_from_slice(&srgb_lut[..]);
        out
    })
}

fn align_row_pixels(w: usize) -> usize {
    w.div_ceil(64) * 64
}

fn histogram_words(raw: &[u8; 4096], total: u32) -> Vec<u32> {
    let mut words = Vec::with_capacity(1027);
    for chunk in raw.as_chunks::<4>().0 {
        words.push(u32::from_le_bytes(*chunk));
    }
    words.push(total);
    words.extend([0u32, 0.0f32.to_bits()]);
    words
}

fn push_histogram_pass(program: &mut Program<'_>, srgb_buf: &str, w: usize, h: usize, row_stride: usize) -> u32 {
    let step = (((w * h) as f64 / 1_000_000.0).sqrt().ceil() as usize).max(1);
    let sampled_w = w.div_ceil(step);
    let sampled_h = h.div_ceil(step);
    program.buffer("tmp:hist", 1024);
    program.clears.push("tmp:hist");
    let params = DarkroomParams {
        count: step as u32,
        bounds: [row_stride as u32, sampled_w as u32, sampled_h as u32, 0],
        ..DarkroomParams::base(local(w, h), local(w, h))
    }
    .words();
    program.passes.push(Pass {
        entry: "histogramSrgb8",
        params,
        bind: vec![(1, srgb_buf.into()), (11, "tmp:hist".into())],
        groups: [sampled_w.div_ceil(16), sampled_h.div_ceil(16)],
    });
    (sampled_w * sampled_h) as u32
}

fn srgb_lut_pack_with_curves(curves: &[lightcraft_color::spline::Lut1; 3]) -> Vec<f32> {
    let base = srgb_lut_pack();
    let mut out = Vec::with_capacity(base.len() + 3072);
    out.extend_from_slice(base);
    out[149] = f32::from_bits(base.len() as u32);
    for lut in curves {
        out.extend_from_slice(&lut.v);
    }
    out
}

impl<'a> Program<'a> {
    fn physical_parameters(&mut self, data: &'a [f32]) {
        self.buffer("tmp:phys", data.len());
        self.writes.push(Write { buffer: "tmp:phys", offset: 0, block: Block::of("phys", data) });
    }

    fn srgb_lut(&mut self, curves: Option<&'a [f32]>) -> String {
        if let Some(data) = curves {
            self.physical_parameters(data);
            "tmp:phys".into()
        } else {
            self.upload("phys:srgb_lut".into(), srgb_lut_pack(), false)
        }
    }

    fn present_srgb8(self, r: Region, stride: usize, overlay: Option<&MaskOverlay<'_>>) -> Option<(u64, Vec<u32>)> {
        let mut program = self;
        let total = push_histogram_pass(&mut program, "tmp:srgb8", r.w, r.h, stride);
        if let Some(overlay) = overlay {
            overlay.push_pass(&mut program, "tmp:srgb8", r.w, r.h, stride);
        }
        let id = next_id();
        program.present = Some(PresentTarget {
            buffer: "tmp:srgb8".into(),
            width: r.w as u32,
            height: r.h as u32,
            row_stride_pixels: stride as u32,
            id,
        });
        let mut raw_hist = [0u8; 4096];
        program.reads.push(Read { buffer: "tmp:hist".into(), into: ReadInto::Bytes(&mut raw_hist) });
        program.run().then(|| (id, histogram_words(&raw_hist, total)))
    }
}

fn film_srgb8_program<'a>(
    dev: &'a Developer,
    textured: &Textured,
    scan: &'a Scan,
    weights: &'a Weights,
    curves: Option<&'a [f32]>,
    stride: usize,
) -> Program<'a> {
    let r = textured.region;
    let mut program = Program::default();
    tables(&mut program, dev, Some(scan), &weights.data);
    let luts = luts(&mut program, dev);
    let phys = program.srgb_lut(curves);
    program.buffer("tmp:srgb8", stride * r.h);
    let base = Frame { flags: 0, radius: 0, count: 0, src: r, dst: r, bounds: [0; 4], taps: [0; 4], aux: [0; 4], scale: 0.0, dev };
    let mut bind = vec![(1, format!("tex:{}", textured.id)), (3, luts), tables_bound(), (2, "tmp:srgb8".into()), (10, phys)];
    let (entry, mut frame) = match field_passes(&mut program, base, weights, textured.frame, r) {
        Some((grained, fields)) => {
            bind.push((6, fields));
            ("filmFinishGrainSrgb8", grained)
        }
        None => ("filmFinishSrgb8", base),
    };
    frame.bounds[2] = stride as u32;
    pass(&mut program, entry, frame, bind);
    program
}

pub fn finish_srgb8_into(
    dev: &Developer,
    textured: &Textured,
    scan: &Scan,
    curves: Option<&[lightcraft_color::spline::Lut1; 3]>,
    out: &mut [[u8; 4]],
) -> bool {
    let r = textured.region;
    if !textured.gpu || out.len() != r.w * r.h {
        return false;
    }
    let weights = Weights::finished(dev, textured.frame);
    let pack = curves.map(srgb_lut_pack_with_curves);
    let mut program = film_srgb8_program(dev, textured, scan, &weights, pack.as_deref(), r.w);
    program.reads.push(Read { buffer: "tmp:srgb8".into(), into: ReadInto::Bytes(out.as_flattened_mut()) });
    program.run()
}

pub fn finish_srgb8_present(
    dev: &Developer,
    textured: &Textured,
    scan: &Scan,
    curves: Option<&[lightcraft_color::spline::Lut1; 3]>,
) -> Option<(u64, Vec<u32>)> {
    finish_srgb8_present_overlaid(dev, textured, scan, curves, None)
}

pub(crate) fn finish_srgb8_present_overlaid(
    dev: &Developer,
    textured: &Textured,
    scan: &Scan,
    curves: Option<&[lightcraft_color::spline::Lut1; 3]>,
    overlay: Option<&MaskOverlay<'_>>,
) -> Option<(u64, Vec<u32>)> {
    let r = textured.region;
    if !textured.gpu || !present_supported() || r.w == 0 || r.h == 0 {
        return None;
    }
    let row_stride = align_row_pixels(r.w);
    let weights = Weights::finished(dev, textured.frame);
    let pack = curves.map(srgb_lut_pack_with_curves);
    film_srgb8_program(dev, textured, scan, &weights, pack.as_deref(), row_stride).present_srgb8(r, row_stride, overlay)
}

fn darkroom_tables(program: &mut Program<'_>) {
    darkroom_tables_with_weights(program, &[]);
}

fn darkroom_tables_with_weights<'a>(program: &mut Program<'a>, weights: &'a [f32]) {
    program.buffer("tables", TABLE_WORDS + weights.len().max(1));
    program.writes.push(Write { buffer: "tables", offset: 0, block: Block::of("log2", log2_table()) });
    program.writes.push(Write { buffer: "tables", offset: 4097, block: Block::of("exp2", exp2_table()) });
    program.writes.push(Write { buffer: "tables", offset: 24971, block: Block::of("cos", grain::cos_table()) });
    if !weights.is_empty() {
        program.writes.push(Write { buffer: "tables", offset: TABLE_WORDS, block: Block::of("weights", weights) });
    }
}

fn darkroom_luts<'a>(program: &mut Program<'a>, read_lut: Option<&'a CubeLut>, view_lut: Option<&'a CubeLut>) -> (Option<String>, usize, usize) {
    let (read, view) = match (read_lut, view_lut) {
        (None, None) => return (None, 0, 0),
        (Some(lut), None) | (None, Some(lut)) => {
            let name = program.upload(format!("lut:{}", lut.id), &lut.data[..], true);
            return (Some(name), 0, 0);
        }
        (Some(read), Some(view)) => (read, view),
    };
    let read_len = read.data.len();
    program.buffer("tmp:luts", (read_len + view.data.len()) * 4);
    for (lut, offset) in [(read, 0), (view, read_len * 4)] {
        let name = program.upload(format!("lut:{}", lut.id), &lut.data[..], true);
        program.copies.push(Copy { from: name, to: "tmp:luts", offset });
    }
    (Some("tmp:luts".to_string()), 0, read_len)
}

#[derive(Clone, Copy)]
struct DarkroomParams<'a> {
    flags: u32,
    radius: u32,
    count: u32,
    src: Region,
    dst: Region,
    bounds: [u32; 4],
    taps: [u32; 4],
    aux: [u32; 4],
    slope: [u32; 4],
    core_axis: [u32; 8],
    read_lut: Option<(&'a CubeLut, usize)>,
    view_lut: Option<(&'a CubeLut, usize)>,
}

impl DarkroomParams<'_> {
    fn base(src: Region, dst: Region) -> DarkroomParams<'static> {
        DarkroomParams {
            flags: 0,
            radius: 0,
            count: 0,
            src,
            dst,
            bounds: [0; 4],
            taps: [0; 4],
            aux: [0; 4],
            slope: [0; 4],
            core_axis: [0; 8],
            read_lut: None,
            view_lut: None,
        }
    }

    fn words(&self) -> Vec<u32> {
        let mut w = vec![0, self.flags, self.radius, self.count];
        for part in [region(self.src), region(self.dst), self.bounds, self.taps, self.aux, self.slope] {
            w.extend(part);
        }
        w.extend(self.core_axis);
        w.extend([0u32; 28]);
        w.extend(lut_words(self.read_lut.map(|(l, _)| l), self.read_lut.map_or(0, |(_, o)| o)));
        w.extend(lut_words(self.view_lut.map(|(l, _)| l), self.view_lut.map_or(0, |(_, o)| o)));
        w
    }
}

const DARK_CLAMP_ZERO: u32 = 2048;
const DARK_OPTICS_FUSE: u32 = 4096;
const DARK_BLEND_DIR: u32 = 8192;
const DARK_GRAIN: u32 = 16384;
const DARK_KEEP_PRE: u32 = 32768;
const DARK_TAIL_EXPAND: u32 = 65536;
const DARK_TAIL_BLUR: u32 = 131072;
const DARK_CORE_EXPAND: u32 = 262144;
const DARK_CORE_BLUR: u32 = 524288;
const KEPT_DARKROOM_SLOTS: [&str; 5] = ["keep:dr:0", "keep:dr:1", "keep:dr:2", "keep:dr:3", "keep:dr:4"];
const KEPT_GRAIN_SLOTS: [&str; 5] = ["keep:grain:0", "keep:grain:1", "keep:grain:2", "keep:grain:3", "keep:grain:4"];
const KEPT_OPTICS_SLOTS: [&str; 5] = ["keep:opt:0", "keep:opt:1", "keep:opt:2", "keep:opt:3", "keep:opt:4"];

pub fn clear_kept_keys() {
    let mut kept = KEPT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    kept.epoch = kept.epoch.wrapping_add(1);
    kept.film = 0;
    kept.darkroom = [0; 5];
    kept.grain = [0; 5];
    kept.optics = [0; 5];
    drop(kept);
    crate::darkroom::clear_scan_cache();
}

struct DarkWeights {
    data: Vec<f32>,
    opt_soft: [u32; 2],
    opt_tight: [u32; 2],
    opt_wide: [u32; 2],
    mtf: Vec<[[u32; 2]; 4]>,
    hal_octaves: Vec<Blur>,
    dir_core: Blur,
    dir_tail: Blur,
    grain_shared: u32,
    grain_layers: u32,
}

impl DarkWeights {
    fn push_kernel(data: &mut Vec<f32>, k: &[f32]) -> [u32; 2] {
        let at = (TABLE_WORDS + data.len()) as u32;
        data.extend(k);
        [at, (k.len() / 2) as u32]
    }

    fn push_octave(data: &mut Vec<f32>, o: &dark_hal::PyrOctave) -> Blur {
        let [at, radius] = Self::push_kernel(data, &o.kernel);
        let down = (TABLE_WORDS + data.len()) as u32;
        data.extend(&o.down);
        let up = (TABLE_WORDS + data.len()) as u32;
        data.extend(&o.up);
        Blur { level: o.level, at, radius, down, down_radius: (o.down.len() / 2) as u32, up }
    }

    fn build(plan: &SpatialPlan) -> DarkWeights {
        let mut data = Vec::new();
        let opt_soft = Self::push_kernel(&mut data, &plan.optics.soft_kernel);
        let opt_tight = Self::push_kernel(&mut data, &plan.optics.glow_tight);
        let opt_wide = Self::push_kernel(&mut data, &plan.optics.glow_wide);
        let mtf = plan
            .mtf
            .layers
            .iter()
            .map(|layer| std::array::from_fn(|g| Self::push_kernel(&mut data, &layer.kernels[g])))
            .collect();
        let hal_octaves = plan.halation.octaves.iter().map(|o| Self::push_octave(&mut data, o)).collect();
        let dir_core = Self::push_octave(&mut data, &plan.dir.core);
        let dir_tail = Self::push_octave(&mut data, &plan.dir.tail);
        let mut grain_shared = 0u32;
        let mut grain_layers = 0u32;
        if let Some(g) = &plan.grain {
            grain_shared = (TABLE_WORDS + data.len()) as u32;
            data.extend(g.shared.kernel.words());
            if let Some(l) = &g.layers {
                grain_layers = (TABLE_WORDS + data.len()) as u32;
                data.extend(l.kernel.words());
            }
        }
        DarkWeights { data, opt_soft, opt_tight, opt_wide, mtf, hal_octaves, dir_core, dir_tail, grain_shared, grain_layers }
    }
}

struct DarkPyr<'a, 'p> {
    program: &'a mut Program<'p>,
    next: usize,
    next_red: usize,
    reduced: Vec<(String, usize, (String, Grid))>,
}

#[derive(Clone, Copy)]
struct AxisOp {
    entry: &'static str,
    at: u32,
    radius: u32,
    scale: usize,
    vertical: bool,
}

type ScalarSum<'a> = (String, f32, Option<&'a (String, Grid)>);
fn axis_params(op: AxisOp, src: Grid) -> DarkroomParams<'static> {
    DarkroomParams {
        flags: if op.vertical { VERTICAL } else { 0 },
        radius: op.radius,
        count: op.scale as u32,
        bounds: [src.0.n as u32, src.1.n as u32, 0, 0],
        aux: [0, 0, op.at, 0],
        ..DarkroomParams::base(region_of(src), region_of(src))
    }
}

struct LastAxis {
    op: AxisOp,
    expands: bool,
    from: (String, Grid),
    to: Grid,
}

fn vertical_axis_words(op: AxisOp, src: Grid) -> [u32; 8] {
    let [x, y, w, h] = grid_words(src);
    [x, y, w, h, src.1.n as u32, op.at, op.radius, op.scale as u32]
}

impl DarkPyr<'_, '_> {
    fn reset_scratch(&mut self) {
        self.next = 0;
    }

    fn reset_all(&mut self) {
        self.next = 0;
        self.next_red = 0;
        self.reduced.clear();
    }

    fn name(&mut self) -> String {
        self.next += 1;
        format!("tmp:dp{}", self.next)
    }

    fn red_name(&mut self) -> String {
        self.next_red += 1;
        format!("tmp:dr{}", self.next_red)
    }

    fn axis_named(&mut self, name: String, op: AxisOp, from: &(String, Grid), to: Grid, sum: Option<(f32, Option<&(String, Grid)>)>) -> (String, Grid) {
        let prev = sum.and_then(|(_, p)| p);
        let to = prev.map_or(to, |(_, pg)| (to.0.meet(pg.0), to.1.meet(pg.1)));
        self.program.buffer(&name, to.0.len() * to.1.len());
        let mut flags = SINGLE | if op.vertical { VERTICAL } else { 0 };
        let mut bind = vec![(6, from.0.clone()), (7, name.clone()), (4, "tables".into())];
        let (taps, weight_bits) = match sum {
            Some((w, Some((pbuf, pg)))) => {
                flags |= ADD | ACCUMULATE;
                bind.push((5, pbuf.clone()));
                (grid_words(*pg), w.to_bits())
            }
            Some((w, None)) => {
                flags |= ADD;
                ([0; 4], w.to_bits())
            }
            None => ([0; 4], 0),
        };
        let src = from.1;
        let params = DarkroomParams {
            flags,
            radius: op.radius,
            count: op.scale as u32,
            bounds: [src.0.n as u32, src.1.n as u32, 0, 0],
            taps,
            aux: [0, 0, op.at, weight_bits],
            ..DarkroomParams::base(region_of(src), region_of(to))
        }
        .words();
        self.program.passes.push(Pass { entry: op.entry, params, bind, groups: grid_groups(to) });
        (name, to)
    }

    fn axis(&mut self, op: AxisOp, from: &(String, Grid), to: Grid) -> (String, Grid) {
        let name = self.name();
        self.axis_named(name, op, from, to, None)
    }

    fn reduce(&mut self, from: &(String, Grid), b: &Blur) -> (String, Grid) {
        if let Some(found) = self.reduced.iter().find(|r| r.0 == from.0 && r.1 == b.level) {
            return found.2.clone();
        }
        let (s, r) = (1 << b.level, b.down_radius as usize);
        let h = AxisOp { entry: "pyramidReduce", at: b.down, radius: b.down_radius, scale: s, vertical: false };
        let v = AxisOp { vertical: true, ..h };
        let across = self.axis(h, from, (from.1.0.down(s, r), from.1.1));
        let red_out = self.red_name();
        let level = self.axis_named(red_out, v, &across, (across.1.0, across.1.1.down(s, r)), None);
        self.reduced.push((from.0.clone(), b.level, level.clone()));
        level
    }

    fn octave(&mut self, from: &(String, Grid), b: &Blur, frame: Size, sum: Option<ScalarSum<'_>>) -> (String, Grid) {
        let r = b.radius as usize;
        let bh = AxisOp { entry: "pyramidBlur", at: b.at, radius: b.radius, scale: 1, vertical: false };
        let bv = AxisOp { vertical: true, ..bh };
        if b.level == 0 {
            let across = self.axis(bh, from, (from.1.0.blur(r), from.1.1));
            let to = (across.1.0, across.1.1.blur(r));
            return match sum {
                Some((dst, w, prev)) => self.axis_named(dst, bv, &across, to, Some((w, prev))),
                None => self.axis(bv, &across, to),
            };
        }
        let s = 1 << b.level;
        let reduced = self.reduce(from, b);
        let across = self.axis(bh, &reduced, (reduced.1.0.blur(r), reduced.1.1));
        let blurred = self.axis(bv, &across, (across.1.0, across.1.1.blur(r)));
        let eh = AxisOp { entry: "pyramidExpand", at: b.up, radius: 0, scale: s, vertical: false };
        let ev = AxisOp { vertical: true, ..eh };
        let up_x = self.axis(eh, &blurred, (blurred.1.0.up(s, frame.w), blurred.1.1));
        let to = (up_x.1.0, up_x.1.1.up(s, frame.h));
        match sum {
            Some((dst, w, prev)) => self.axis_named(dst, ev, &up_x, to, Some((w, prev))),
            None => self.axis(ev, &up_x, to),
        }
    }

    fn axis4_named(&mut self, name: String, op: AxisOp, from: &(String, Grid), to: Grid) -> (String, Grid) {
        self.program.buffer(&name, to.0.len() * to.1.len() * 4);
        let bind = vec![(3, from.0.clone()), (9, name.clone()), (4, "tables".into())];
        let params = DarkroomParams { dst: region_of(to), ..axis_params(op, from.1) }.words();
        self.program.passes.push(Pass { entry: op.entry, params, bind, groups: grid_groups(to) });
        (name, to)
    }

    fn axis4(&mut self, op: AxisOp, from: &(String, Grid), to: Grid) -> (String, Grid) {
        let name = self.name();
        self.axis4_named(name, op, from, to)
    }

    fn reduce4(&mut self, from: &(String, Grid), b: &Blur) -> (String, Grid) {
        if let Some(found) = self.reduced.iter().find(|r| r.0 == from.0 && r.1 == b.level) {
            return found.2.clone();
        }
        let (s, r) = (1 << b.level, b.down_radius as usize);
        let h = AxisOp { entry: "pyramidReduce4", at: b.down, radius: b.down_radius, scale: s, vertical: false };
        let v = AxisOp { vertical: true, ..h };
        let across = self.axis4(h, from, (from.1.0.down(s, r), from.1.1));
        let red_out = self.red_name();
        let level = self.axis4_named(red_out, v, &across, (across.1.0, across.1.1.down(s, r)));
        self.reduced.push((from.0.clone(), b.level, level.clone()));
        level
    }

    fn octave4_but_last(&mut self, from: &(String, Grid), b: &Blur, frame: Size) -> LastAxis {
        let r = b.radius as usize;
        let bh = AxisOp { entry: "pyramidBlur4", at: b.at, radius: b.radius, scale: 1, vertical: false };
        let bv = AxisOp { vertical: true, ..bh };
        if b.level == 0 {
            let across = self.axis4(bh, from, (from.1.0.blur(r), from.1.1));
            let to = (across.1.0, across.1.1.blur(r));
            return LastAxis { op: bv, expands: false, from: across, to };
        }
        let s = 1 << b.level;
        let reduced = self.reduce4(from, b);
        let across = self.axis4(bh, &reduced, (reduced.1.0.blur(r), reduced.1.1));
        let blurred = self.axis4(bv, &across, (across.1.0, across.1.1.blur(r)));
        let eh = AxisOp { entry: "pyramidExpand4", at: b.up, radius: 0, scale: s, vertical: false };
        let up_x = self.axis4(eh, &blurred, (blurred.1.0.up(s, frame.w), blurred.1.1));
        let to = (up_x.1.0, up_x.1.1.up(s, frame.h));
        LastAxis { op: AxisOp { vertical: true, ..eh }, expands: true, from: up_x, to }
    }

    fn octave4(&mut self, from: &(String, Grid), b: &Blur, frame: Size) -> (String, Grid) {
        let last = self.octave4_but_last(from, b, frame);
        self.axis4(last.op, &last.from, last.to)
    }
}

fn grain_field_key(g: &GrainPlan, frame: Size, out: Region) -> String {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mix = |h: &mut u64, v: u64| *h = (*h ^ v).wrapping_mul(0x100_0000_01b3);
    for v in [frame.w as u64, frame.h as u64, out.x as u64, out.y as u64, out.w as u64, out.h as u64, u64::from(g.seed)] {
        mix(&mut h, v);
    }
    let mix_field = |h: &mut u64, f: &Field| {
        let [ox, oy] = f.origin(frame, out);
        mix(h, ox as u64);
        mix(h, oy as u64);
        mix(h, f.margin as u64);
        mix(h, f.kernel.radius as u64);
        for w in f.kernel.words() {
            mix(h, u64::from(w.to_bits()));
        }
    };
    mix_field(&mut h, &g.shared);
    mix(&mut h, u64::from(g.layers.is_some()));
    if let Some(l) = &g.layers {
        mix_field(&mut h, l);
    }
    format!("grain:{h:016x}")
}

struct GrainTargets<'a> {
    pre: &'a str,
    tex: &'a str,
    keep: Option<(&'static str, String, bool)>,
}

fn darkroom_grain_passes(
    program: &mut Program,
    g: &GrainPlan,
    weights: &DarkWeights,
    frame: Size,
    out: Region,
    targets: GrainTargets<'_>,
) {
    let field_buf = grain_field_passes(program, g, weights, frame, out, targets.keep);
    let apply_params = DarkroomParams::base(out, out).words();
    program.passes.push(Pass {
        entry: "darkroomGrainApply",
        params: apply_params,
        bind: vec![(1, targets.pre.into()), (6, field_buf.into()), (2, targets.tex.into()), (10, "tmp:phys".into())],
        groups: groups(out),
    });
}

fn grain_field_passes(
    program: &mut Program,
    g: &GrainPlan,
    weights: &DarkWeights,
    frame: Size,
    out: Region,
    keep: Option<(&'static str, String, bool)>,
) -> &'static str {
    let m = g.layers.as_ref().map_or(g.shared.margin, |l| l.margin.max(g.shared.margin));
    let (nw, nh) = (out.w + 2 * m, out.h + 2 * m);
    let planes = if g.layers.is_some() { 4 } else { 1 };
    let out_len = out.w * out.h;
    let (field_buf, reuse_field) = match keep {
        Some((buf, k, need)) => {
            program.keep.push(Keep { buffer: buf, id: k, need });
            (buf, need)
        }
        None => ("tmp:field", false),
    };
    program.buffer(field_buf, out_len * planes);
    if !reuse_field {
        let needs_fallback = g.shared.kernel.radius > GRAIN_TILED_MAX_RADIUS
            || g.layers.as_ref().is_some_and(|l| l.kernel.radius > GRAIN_TILED_MAX_RADIUS);
        if needs_fallback {
            program.buffer("tmp:noise", nw * nh);
            program.buffer("tmp:columns", nw * out.h * 3);
        }
        let mut run_field = |field: &Field, kernel_at: u32, seed: u32, plane: usize| {
            let (fm, fr) = (field.margin, field.kernel.radius as u32);
            let [ox, oy] = field.origin(frame, out);
            let aux = [0, (plane * out_len) as u32, kernel_at, 0];
            if field.kernel.radius <= GRAIN_TILED_MAX_RADIUS {
                let p_tiled = DarkroomParams {
                    count: seed,
                    radius: fr,
                    taps: [ox as u32, oy as u32, 0, 0],
                    aux,
                    ..DarkroomParams::base(local(out.w, out.h), local(out.w, out.h))
                }
                .words();
                program.passes.push(Pass {
                    entry: "grainFieldTiled",
                    params: p_tiled,
                    bind: vec![(7, field_buf.into()), (4, "tables".into())],
                    groups: [out.w.div_ceil(16), out.h.div_ceil(16)],
                });
                return;
            }
            let (fnw, fnh) = (out.w + 2 * fm, out.h + 2 * fm);
            let p_noise = DarkroomParams {
                count: seed,
                aux: [ox as u32, oy as u32, 0, 0],
                ..DarkroomParams::base(local(fnw, fnh), local(fnw, fnh))
            }
            .words();
            program.passes.push(Pass {
                entry: "grainNoise",
                params: p_noise,
                bind: vec![(7, "tmp:noise".into()), (4, "tables".into())],
                groups: groups(local(fnw, fnh)),
            });
            let p_vert = DarkroomParams { radius: fr, aux, ..DarkroomParams::base(local(fnw, fnh), local(fnw, out.h)) }.words();
            program.passes.push(Pass {
                entry: "grainVertical",
                params: p_vert,
                bind: vec![(6, "tmp:noise".into()), (2, "tmp:columns".into()), (4, "tables".into())],
                groups: groups(local(fnw, out.h)),
            });
            let p_horiz = DarkroomParams { radius: fr, aux, ..DarkroomParams::base(local(fnw, out.h), local(out.w, out.h)) }.words();
            program.passes.push(Pass {
                entry: "grainHorizontal",
                params: p_horiz,
                bind: vec![(1, "tmp:columns".into()), (7, field_buf.into()), (4, "tables".into())],
                groups: groups(local(out.w, out.h)),
            });
        };
        run_field(&g.shared, weights.grain_shared, g.seed, 0);
        if let Some(layers) = &g.layers {
            for (k, seed) in Grain::layer_seeds(g.seed).into_iter().enumerate() {
                run_field(layers, weights.grain_layers, seed, k + 1);
            }
        }
    }
    field_buf
}

const OPTICS_TILED_MAX_RADIUS: usize = 24;

#[derive(Clone)]
struct DarkKeeps {
    pre: Option<(&'static str, String, bool)>,
    grain: Option<(&'static str, String, bool)>,
    optics: Option<(&'static str, String, bool)>,
}

fn optics_key(dark: &Darkroom, scene_id: u64, r_mtf: Region) -> String {
    let r = &dark.request;
    let bloom_id = dark.bloom.as_ref().map_or(0, |b| b.id);
    format!(
        "phys-opt:{scene_id}:{}:{}:{}:{}:{:?}:{}:{bloom_id}",
        r_mtf.x, r_mtf.y, r_mtf.w, r_mtf.h, r.format, r.lens_character
    )
}

fn darkroom_spatial_run(
    dark: &Darkroom,
    scene: &Scene,
    out: Region,
    plan: &SpatialPlan,
    weights: &DarkWeights,
    keeps: DarkKeeps,
) -> Option<Textured> {
    let frame = scene.frame;
    let region = scene.region;
    let reuse = keeps.pre.as_ref().is_some_and(|k| k.2);
    let phys = dark_pack::pack_spatial_develop(dark, plan);
    let mut program = Program::default();
    darkroom_tables_with_weights(&mut program, &weights.data);
    program.physical_parameters(&phys);
    let id = next_id();
    let tex = format!("tex:{id}");
    program.buffer(&tex, out.w * out.h * 3);

    if reuse {
        if let (Some((buf, k, need)), Some(g)) = (keeps.pre, &plan.grain) {
            program.keep.push(Keep { buffer: buf, id: k, need });
            program.buffer(buf, out.w * out.h * 3);
            darkroom_grain_passes(&mut program, g, weights, frame, out, GrainTargets { pre: buf, tex: &tex, keep: keeps.grain });
            return program.run().then_some(Textured { id, region: out, rgb: Vec::new(), gpu: true, lumas: None, frame });
        }
        return None;
    }

    let r_dir = out.grown(plan.dir.reach, frame);
    let r_hal = r_dir.grown(plan.halation.reach, frame);
    let r_mtf = r_hal.grown(plan.mtf.max_radius, frame);
    let sens_n = dark.negative.spec.sensing_layers;
    let frame_bounds = [frame.w as u32, frame.h as u32, 0, 0];

    let exp_idx = dark_exp::table_index(dark.request.stock, dark.negative.tungsten);
    let exp_table = dark_exp::table_for(dark.request.stock, dark.negative.tungsten);
    let exp_grid_buf = program.upload(format!("phys:exp:{exp_idx}"), &exp_table.data[..], false);

    let mtf_len = r_mtf.w * r_mtf.h;
    let opt_reuse = plan.optics.active && keeps.optics.as_ref().is_some_and(|k| k.2);
    let opt_out = if opt_reuse {
        let (buf, k, need) = keeps.optics.unwrap();
        program.keep.push(Keep { buffer: buf, id: k, need });
        program.buffer(buf, mtf_len * 3);
        (buf.to_string(), r_mtf, 0u32, false, None)
    } else if plan.optics.active {
        let scene_buf = program.upload(scene_name(scene), &scene.rgb[..], false);
        let ca_r = r_mtf.grown(plan.optics.blur_margin, frame);
        program.buffer("tmp:ca", ca_r.w * ca_r.h * 3);
        let p_ca = DarkroomParams { bounds: frame_bounds, ..DarkroomParams::base(region, ca_r) }.words();
        program.passes.push(Pass {
            entry: "darkroomOpticsCa",
            params: p_ca,
            bind: vec![(1, scene_buf), (2, "tmp:ca".into()), (10, "tmp:phys".into())],
            groups: groups(ca_r),
        });
        program.buffer("tmp:opt_blurs", 2 * mtf_len * 3);
        let opt_specs = [
            (weights.opt_soft, 0u32, 0u32, 0u32),
            (weights.opt_tight, (mtf_len * 3) as u32, ADD, 0.6f32.to_bits()),
            (weights.opt_wide, (mtf_len * 3) as u32, ADD | ACCUMULATE, 0.4f32.to_bits()),
        ];
        for ([ker_at, ker_r], dst_off, write_flags, write_amp) in opt_specs {
            let r = ker_r as usize;
            if r == 0 {
                let p = DarkroomParams {
                    flags: write_flags,
                    radius: 0,
                    bounds: frame_bounds,
                    aux: [0, dst_off, ker_at, write_amp],
                    ..DarkroomParams::base(ca_r, r_mtf)
                }
                .words();
                program.passes.push(Pass {
                    entry: "darkroomBlur3",
                    params: p,
                    bind: vec![(1, "tmp:ca".into()), (2, "tmp:opt_blurs".into()), (4, "tables".into())],
                    groups: groups(r_mtf),
                });
            } else {
                let mid_r = Region {
                    x: r_mtf.x,
                    y: r_mtf.y.saturating_sub(r),
                    w: r_mtf.w,
                    h: (r_mtf.y + r_mtf.h + r).min(frame.h) - r_mtf.y.saturating_sub(r),
                };
                let mid_name = "tmp:opt_mid".to_string();
                program.buffer(&mid_name, mid_r.w * mid_r.h * 3);
                let tiled = r <= OPTICS_TILED_MAX_RADIUS;
                let ph = DarkroomParams {
                    radius: ker_r,
                    bounds: frame_bounds,
                    aux: [0, 0, ker_at, 0],
                    ..DarkroomParams::base(ca_r, mid_r)
                }
                .words();
                program.passes.push(Pass {
                    entry: if tiled { "darkroomBlur3TiledH" } else { "darkroomBlur3" },
                    params: ph,
                    bind: vec![(1, "tmp:ca".into()), (2, mid_name.clone()), (4, "tables".into())],
                    groups: groups(mid_r),
                });
                let pv = DarkroomParams {
                    flags: VERTICAL | write_flags,
                    radius: ker_r,
                    bounds: frame_bounds,
                    aux: [0, dst_off, ker_at, write_amp],
                    ..DarkroomParams::base(mid_r, r_mtf)
                }
                .words();
                program.passes.push(Pass {
                    entry: if tiled { "darkroomBlur3TiledV" } else { "darkroomBlur3" },
                    params: pv,
                    bind: vec![(1, mid_name), (2, "tmp:opt_blurs".into()), (4, "tables".into())],
                    groups: groups(r_mtf),
                });
            }
        }
        let bloom_buf = dark.bloom.as_ref().map(|bf| program.upload(format!("phys:bloom:{}", bf.id), &bf.rgb[..], false));
        if let Some((buf, k, need)) = keeps.optics {
            program.keep.push(Keep { buffer: buf, id: k, need });
            program.buffer(buf, mtf_len * 3);
            let p_comp = DarkroomParams { bounds: frame_bounds, ..DarkroomParams::base(ca_r, r_mtf) }.words();
            let mut comp_bind = vec![
                (1, "tmp:ca".into()),
                (8, "tmp:opt_blurs".into()),
                (2, buf.into()),
                (4, "tables".into()),
                (10, "tmp:phys".into()),
            ];
            if let Some(bloom_buf) = bloom_buf {
                comp_bind.push((5, bloom_buf));
            }
            program.passes.push(Pass {
                entry: "darkroomOpticsCompose",
                params: p_comp,
                bind: comp_bind,
                groups: groups(r_mtf),
            });
            (buf.to_string(), r_mtf, 0u32, false, None)
        } else {
            ("tmp:ca".to_string(), ca_r, DARK_OPTICS_FUSE, true, bloom_buf)
        }
    } else {
        let scene_buf = program.upload(scene_name(scene), &scene.rgb[..], false);
        (scene_buf, region, DARK_CLAMP_ZERO, false, None)
    };

    program.buffer("tmp:exp", sens_n * mtf_len);
    let p_exp = DarkroomParams { flags: opt_out.2, bounds: frame_bounds, ..DarkroomParams::base(opt_out.1, r_mtf) }.words();
    let mut exp_bind = vec![
        (1, opt_out.0),
        (4, "tables".into()),
        (6, exp_grid_buf),
        (7, "tmp:exp".into()),
        (10, "tmp:phys".into()),
    ];
    if opt_out.3 {
        exp_bind.push((8, "tmp:opt_blurs".into()));
        if let Some(bloom_buf) = opt_out.4 {
            exp_bind.push((5, bloom_buf));
        }
    }
    if let Some(df) = dark.depth.as_ref().filter(|_| dark.request.depth_sculpt > 0.0) {
        let dscene_buf = program.upload(format!("phys:dscene:{}", df.id), &df.scene_maps[..], false);
        exp_bind.push((3, dscene_buf));
    }
    program.passes.push(Pass {
        entry: "darkroomExpose",
        params: p_exp,
        bind: exp_bind,
        groups: groups(r_mtf),
    });

    let hal_len = r_hal.w * r_hal.h;
    program.buffer("tmp:mtf", sens_n * hal_len);
    for (k, layer) in plan.mtf.layers.iter().enumerate() {
        let max_r = weights.mtf[k].iter().map(|&[_, r]| r as usize).max().unwrap_or(0);
        if max_r <= MTF_TILED_MAX_RADIUS {
            let packed_radii = weights.mtf[k]
                .iter()
                .enumerate()
                .fold(0u32, |acc, (g, &[_, r])| acc | ((r & 0xff) << (g * 8)));
            let p_tiled4 = DarkroomParams {
                radius: max_r as u32,
                count: packed_radii,
                bounds: frame_bounds,
                taps: [weights.mtf[k][0][0], weights.mtf[k][1][0], weights.mtf[k][2][0], weights.mtf[k][3][0]],
                aux: [(k * mtf_len) as u32, (k * hal_len) as u32, 0, 0],
                slope: layer.amps.map(f32::to_bits),
                ..DarkroomParams::base(r_mtf, r_hal)
            }
            .words();
            program.passes.push(Pass {
                entry: "darkroomMtfTiled4",
                params: p_tiled4,
                bind: vec![(6, "tmp:exp".into()), (7, "tmp:mtf".into()), (4, "tables".into())],
                groups: groups(r_hal),
            });
            continue;
        }
        for g in 0..4 {
            let [ker_at, ker_r] = weights.mtf[k][g];
            let r = ker_r as usize;
            let mut flags = ADD;
            if g > 0 {
                flags |= ACCUMULATE;
            }
            if g == 3 {
                flags |= DARK_CLAMP_ZERO;
            }
            if r > 0 && r <= MTF_TILED_MAX_RADIUS {
                let p_tiled = DarkroomParams {
                    flags,
                    radius: ker_r,
                    bounds: frame_bounds,
                    aux: [(k * mtf_len) as u32, (k * hal_len) as u32, ker_at, layer.amps[g].to_bits()],
                    ..DarkroomParams::base(r_mtf, r_hal)
                }
                .words();
                program.passes.push(Pass {
                    entry: "darkroomMtfTiled",
                    params: p_tiled,
                    bind: vec![(6, "tmp:exp".into()), (7, "tmp:mtf".into()), (4, "tables".into())],
                    groups: groups(r_hal),
                });
                continue;
            }
            let mid_r = Region {
                x: r_hal.x,
                y: r_hal.y.saturating_sub(r),
                w: r_hal.w,
                h: (r_hal.y + r_hal.h + r).min(frame.h) - r_hal.y.saturating_sub(r),
            };
            let mid_name = "tmp:mtf_h".to_string();
            program.buffer(&mid_name, mid_r.w * mid_r.h);
            let ph = DarkroomParams {
                radius: ker_r,
                bounds: frame_bounds,
                aux: [(k * mtf_len) as u32, 0, ker_at, 0],
                ..DarkroomParams::base(r_mtf, mid_r)
            }
            .words();
            program.passes.push(Pass {
                entry: "darkroomBlur1",
                params: ph,
                bind: vec![(6, "tmp:exp".into()), (7, mid_name.clone()), (4, "tables".into())],
                groups: groups(mid_r),
            });
            let pv = DarkroomParams {
                flags: VERTICAL | flags,
                radius: ker_r,
                bounds: frame_bounds,
                aux: [0, (k * hal_len) as u32, ker_at, layer.amps[g].to_bits()],
                ..DarkroomParams::base(mid_r, r_hal)
            }
            .words();
            program.passes.push(Pass {
                entry: "darkroomBlur1",
                params: pv,
                bind: vec![(6, mid_name), (7, "tmp:mtf".into()), (4, "tables".into())],
                groups: groups(r_hal),
            });
        }
    }

    let dir_len = r_dir.w * r_dir.h;
    program.buffer("tmp:hal_out", sens_n * dir_len);
    let packed_dir = sens_n > 1;
    let first4 = "tmp:first4".to_string();
    let (apply_entry, mut apply_bind) = if packed_dir {
        program.buffer(&first4, dir_len * 4);
        ("darkroomHalationFirstPlane4", vec![(7, "tmp:hal_out".to_string()), (9, first4.clone()), (4, "tables".into()), (10, "tmp:phys".into())])
    } else {
        ("darkroomHalationApply", vec![(7, "tmp:hal_out".to_string()), (10, "tmp:phys".into())])
    };
    apply_bind.push((6, "tmp:mtf".into()));
    let mut pyr = DarkPyr { program: &mut program, next: 0, next_red: 0, reduced: Vec::new() };
    if plan.halation.active {
        pyr.program.buffer("tmp:hal_src", hal_len);
        let p_src = DarkroomParams::base(r_hal, r_hal).words();
        pyr.program.passes.push(Pass {
            entry: "darkroomHalationSource",
            params: p_src,
            bind: vec![(6, "tmp:mtf".into()), (7, "tmp:hal_src".into()), (10, "tmp:phys".into())],
            groups: groups(r_hal),
        });
        let span = |lo: usize, len: usize, n: usize| Span { lo, hi: lo + len, n };
        let hal_grid: Grid = (span(r_hal.x, r_hal.w, frame.w), span(r_hal.y, r_hal.h, frame.h));
        let mut sum: Option<(String, Grid)> = None;
        for (idx, (oct_blur, &w)) in weights.hal_octaves.iter().zip(&plan.halation.weights).enumerate() {
            pyr.reset_scratch();
            let next_sum = if idx % 2 == 0 { "tmp:hal_sum_a" } else { "tmp:hal_sum_b" }.to_string();
            let acc = pyr.octave(&("tmp:hal_src".to_string(), hal_grid), oct_blur, frame, Some((next_sum, w, sum.as_ref())));
            sum = Some(acc);
        }
        let (glow_buf, glow_grid) = sum.unwrap();
        let p_apply = DarkroomParams {
            count: 1,
            taps: grid_words(glow_grid),
            ..DarkroomParams::base(r_hal, r_dir)
        }
        .words();
        apply_bind.push((5, glow_buf));
        pyr.program.passes.push(Pass { entry: apply_entry, params: p_apply, bind: apply_bind, groups: groups(r_dir) });
    } else {
        let p_apply = DarkroomParams { count: 0, ..DarkroomParams::base(r_hal, r_dir) }.words();
        pyr.program.passes.push(Pass { entry: apply_entry, params: p_apply, bind: apply_bind, groups: groups(r_dir) });
    }

    let out_len = out.w * out.h;
    let span = |lo: usize, len: usize, n: usize| Span { lo, hi: lo + len, n };
    let dir_grid: Grid = (span(r_dir.x, r_dir.w, frame.w), span(r_dir.y, r_dir.h, frame.h));
    let mut develop_bind: Vec<(u32, String)> = vec![(6, "tmp:hal_out".into()), (4, "tables".into()), (10, "tmp:phys".into())];
    let (develop_entry, mut develop) = if packed_dir {
        pyr.reset_all();
        let develop = if plan.dir.tail.is_identity() {
            let core_res = if plan.dir.core.is_identity() {
                (first4.clone(), dir_grid)
            } else {
                pyr.octave4(&(first4.clone(), dir_grid), &weights.dir_core, frame)
            };
            let core_region = region_of(core_res.1);
            develop_bind.extend([(3, core_res.0), (8, first4)]);
            DarkroomParams { flags: DARK_BLEND_DIR, taps: grid_words(dir_grid), ..DarkroomParams::base(core_region, out) }
        } else {
            let core = (!plan.dir.core.is_identity()).then(|| pyr.octave4_but_last(&(first4.clone(), dir_grid), &weights.dir_core, frame));
            let tail = pyr.octave4_but_last(&(first4.clone(), dir_grid), &weights.dir_tail, frame);
            let along = axis_params(tail.op, tail.from.1);
            let tail_flag = if tail.expands { DARK_TAIL_EXPAND } else { DARK_TAIL_BLUR };
            develop_bind.push((3, tail.from.0));
            let fused = DarkroomParams { flags: along.flags | tail_flag, taps: grid_words(dir_grid), dst: out, ..along };
            match core {
                None => {
                    develop_bind.push((8, first4));
                    DarkroomParams { slope: grid_words(dir_grid), ..fused }
                }
                Some(core) => {
                    let core_flag = if core.expands { DARK_CORE_EXPAND } else { DARK_CORE_BLUR };
                    let core_axis = vertical_axis_words(core.op, core.from.1);
                    develop_bind.push((8, core.from.0));
                    DarkroomParams { flags: fused.flags | core_flag, slope: grid_words(core.to), core_axis, ..fused }
                }
            }
        };
        ("darkroomDevelopGrain4", develop)
    } else {
        pyr.program.buffer("tmp:spread", sens_n * out_len);
        for j in 0..sens_n {
            pyr.reset_all();
            let first_j = "tmp:first".to_string();
            pyr.program.buffer(&first_j, dir_len);
            let p_first = DarkroomParams { count: j as u32, ..DarkroomParams::base(r_dir, r_dir) }.words();
            pyr.program.passes.push(Pass {
                entry: "darkroomFirstPlane",
                params: p_first,
                bind: vec![(6, "tmp:hal_out".into()), (7, first_j.clone()), (4, "tables".into()), (10, "tmp:phys".into())],
                groups: groups(r_dir),
            });
            let core_res = if plan.dir.core.is_identity() {
                (first_j.clone(), dir_grid)
            } else {
                pyr.octave(&(first_j.clone(), dir_grid), &weights.dir_core, frame, None)
            };
            let tail_res = if plan.dir.tail.is_identity() {
                (first_j, dir_grid)
            } else {
                pyr.octave(&(first_j, dir_grid), &weights.dir_tail, frame, None)
            };
            let p_blend = DarkroomParams {
                taps: grid_words(tail_res.1),
                aux: [0, (j * out_len) as u32, 0, 0],
                ..DarkroomParams::base(region_of(core_res.1), out)
            }
            .words();
            pyr.program.passes.push(Pass {
                entry: "darkroomDirBlend",
                params: p_blend,
                bind: vec![(6, core_res.0), (5, tail_res.0), (7, "tmp:spread".into()), (10, "tmp:phys".into())],
                groups: groups(out),
            });
        }
        develop_bind.push((1, "tmp:spread".into()));
        ("darkroomDevelopGrain", DarkroomParams::base(r_dir, out))
    };

    if let Some(g) = &plan.grain {
        let field_buf = grain_field_passes(&mut program, g, weights, frame, out, keeps.grain);
        develop_bind.push((5, field_buf.into()));
        develop.flags |= DARK_GRAIN;
        if let Some((buf, k, need)) = keeps.pre {
            program.keep.push(Keep { buffer: buf, id: k, need });
            program.buffer(buf, out_len * 3);
            develop_bind.push((7, buf.into()));
            develop.flags |= DARK_KEEP_PRE;
        }
    }
    develop_bind.push((2, tex.clone()));
    program.passes.push(Pass { entry: develop_entry, params: develop.words(), bind: develop_bind, groups: groups(out) });

    program.run().then_some(Textured { id, region: out, rgb: Vec::new(), gpu: true, lumas: None, frame })
}

pub fn darkroom_textured(dark: &Darkroom, scene: &Scene, out: Region) -> Option<Textured> {
    darkroom_textured_in_slot(dark, scene, out, Some(0))
}

pub fn darkroom_textured_in_slot(dark: &Darkroom, scene: &Scene, out: Region, keep_slot: Option<usize>) -> Option<Textured> {
    let region = scene.region;
    if !installed() || region.w * region.h == 0 || scene.rgb.len() != region.w * region.h {
        return None;
    }
    if scene.frame.short_edge() > 64 {
        let plan = SpatialPlan::build(dark, scene.frame);
        let weights = DarkWeights::build(&plan);
        let slot = keep_slot.filter(|&s| s < KEPT_DARKROOM_SLOTS.len());
        let pre_key = slot.and_then(|s| plan.grain.as_ref().map(|_| (s, KEPT_DARKROOM_SLOTS[s], dark.pre_grain_key(scene.id, out))));
        let pre_hash = pre_key.as_ref().map(|(_, _, k)| key_hash(k));
        let grain_key = slot.and_then(|gs| plan.grain.as_ref().map(|g| (gs, KEPT_GRAIN_SLOTS[gs], grain_field_key(g, scene.frame, out))));
        let grain_hash = grain_key.as_ref().map(|(_, _, k)| key_hash(k));
        let r_dir = out.grown(plan.dir.reach, scene.frame);
        let r_hal = r_dir.grown(plan.halation.reach, scene.frame);
        let r_mtf = r_hal.grown(plan.mtf.max_radius, scene.frame);
        let opt_key = slot.and_then(|s| plan.optics.active.then(|| (s, KEPT_OPTICS_SLOTS[s], optics_key(dark, scene.id, r_mtf))));
        let opt_hash = opt_key.as_ref().map(|(_, _, k)| key_hash(k));
        let (start_epoch, pre_hit, grain_hit, opt_hit) = {
            let kept = KEPT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
            (
                kept.epoch,
                pre_key.as_ref().zip(pre_hash).is_some_and(|((s, _, _), ph)| ph == kept.darkroom[*s]),
                grain_key.as_ref().zip(grain_hash).is_some_and(|((gs, _, _), gh)| gh == kept.grain[*gs]),
                opt_key.as_ref().zip(opt_hash).is_some_and(|((os, _, _), oh)| oh == kept.optics[*os]),
            )
        };
        let run_with_caches = |pre_arg: Option<(&'static str, String, bool)>| -> Option<Textured> {
            let need_pre = pre_arg.as_ref().is_some_and(|k| k.2);
            let run_opt = |opt_arg: Option<(&'static str, String, bool)>| -> Option<Textured> {
                if grain_hit
                    && let Some((_, gbuf, gk)) = grain_key.clone()
                    && let Some(done) = darkroom_spatial_run(
                        dark,
                        scene,
                        out,
                        &plan,
                        &weights,
                        DarkKeeps { pre: pre_arg.clone(), grain: Some((gbuf, gk, true)), optics: opt_arg.clone() },
                    )
                {
                    return Some(done);
                }
                let done = darkroom_spatial_run(
                    dark,
                    scene,
                    out,
                    &plan,
                    &weights,
                    DarkKeeps {
                        pre: pre_arg.clone(),
                        grain: grain_key.as_ref().map(|&(_, gbuf, ref gk)| (gbuf, gk.clone(), false)),
                        optics: opt_arg,
                    },
                )?;
                if let (Some((gs, _, _)), Some(gh)) = (grain_key.as_ref(), grain_hash) {
                    let mut kept = KEPT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
                    if kept.epoch == start_epoch {
                        kept.grain[*gs] = gh;
                    }
                }
                Some(done)
            };
            if need_pre {
                return run_opt(None);
            }
            if opt_hit
                && let Some((_, obuf, ok)) = opt_key.clone()
                && let Some(done) = run_opt(Some((obuf, ok, true)))
            {
                return Some(done);
            }
            let done = run_opt(opt_key.as_ref().map(|&(_, obuf, ref ok)| (obuf, ok.clone(), false)))?;
            if let (Some((os, _, _)), Some(oh)) = (opt_key.as_ref(), opt_hash) {
                let mut kept = KEPT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
                if kept.epoch == start_epoch {
                    kept.optics[*os] = oh;
                }
            }
            Some(done)
        };
        if pre_hit
            && let Some((_, buf, k)) = pre_key.clone()
            && let Some(done) = run_with_caches(Some((buf, k, true)))
        {
            return Some(done);
        }
        let done = run_with_caches(pre_key.as_ref().map(|&(_, buf, ref k)| (buf, k.clone(), false)))?;
        if let (Some((s, _, _)), Some(h)) = (pre_key, pre_hash) {
            let mut kept = KEPT_KEYS.lock().unwrap_or_else(|e| e.into_inner());
            if kept.epoch == start_epoch {
                kept.darkroom[s] = h;
            }
        }
        return Some(done);
    }
    let phys = dark_pack::pack_develop(dark);
    let exp_idx = dark_exp::table_index(dark.request.stock, dark.negative.tungsten);
    let exp_table = dark_exp::table_for(dark.request.stock, dark.negative.tungsten);
    let mut program = Program::default();
    darkroom_tables(&mut program);
    let scene_buf = program.upload(scene_name(scene), &scene.rgb[..], false);
    let exp_buf = program.upload(format!("phys:exp:{exp_idx}"), &exp_table.data[..], false);
    program.physical_parameters(&phys);
    let id = next_id();
    let tex = format!("tex:{id}");
    program.buffer(&tex, out.w * out.h * 3);
    let params = DarkroomParams::base(region, out).words();
    let bind = vec![
        (1, scene_buf),
        (2, tex),
        (4, "tables".into()),
        (6, exp_buf),
        (10, "tmp:phys".into()),
    ];
    program.passes.push(Pass { entry: "darkroomDevelop", params, bind, groups: groups(out) });
    program.run().then_some(Textured { id, region: out, rgb: Vec::new(), gpu: true, lumas: None, frame: scene.frame })
}

pub(crate) fn darkroom_samples(dark: &Darkroom, textured: &Textured, grid: MeterGrid) -> Option<Vec<[f32; 3]>> {
    let count = grid.len();
    let phys = dark_pack::pack_samples(dark);
    let mut program = Program::default();
    darkroom_tables(&mut program);
    let read = dark.read_lut.as_deref().filter(|_| dark.negative.spec.kind == crate::darkroom::FilmKind::Negative);
    let (luts, read_off, _) = darkroom_luts(&mut program, read, None);
    program.physical_parameters(&phys);
    program.buffer("tmp:samples", count * 3);
    let params = DarkroomParams {
        count: count as u32,
        aux: [grid.cols as u32, grid.rows as u32, 0, 0],
        read_lut: read.map(|l| (l, read_off)),
        ..DarkroomParams::base(textured.region, textured.region)
    }
    .words();
    let mut bind = vec![
        (1, format!("tex:{}", textured.id)),
        (2, "tmp:samples".into()),
        (4, "tables".into()),
        (10, "tmp:phys".into()),
    ];
    if let Some(l) = luts {
        bind.push((3, l));
    }
    program.passes.push(Pass { entry: "darkroomSamples", params, bind, groups: [count.div_ceil(256), 1] });
    let mut out = vec![[0.0f32; 3]; count];
    program.reads.push(Read { buffer: "tmp:samples".into(), into: ReadInto::Float(out.as_flattened_mut()) });
    program.run().then_some(out)
}

enum PrintOutput {
    Linear,
    Srgb8 { stride: usize },
}

fn darkroom_finish_program<'a>(dark: &'a Darkroom, textured: &Textured, parameters: &'a [f32], output: PrintOutput) -> Program<'a> {
    let r = textured.region;
    let (entry, target, row_words, stride) = match output {
        PrintOutput::Linear => ("darkroomFinish", "tmp:toned", r.w * 3, 0),
        PrintOutput::Srgb8 { stride } => ("darkroomFinishSrgb8", "tmp:srgb8", stride, stride),
    };
    let mut program = Program::default();
    darkroom_tables(&mut program);
    let read = dark.read_lut.as_deref();
    let view = dark.print.view_lut.as_deref();
    let (luts, read_off, view_off) = darkroom_luts(&mut program, read, view);
    program.physical_parameters(parameters);
    program.buffer(target, row_words * r.h);
    let params = DarkroomParams {
        bounds: [0, 0, stride as u32, 0],
        read_lut: read.map(|l| (l, read_off)),
        view_lut: view.map(|l| (l, view_off)),
        ..DarkroomParams::base(r, r)
    }
    .words();
    let mut bind = vec![(1, format!("tex:{}", textured.id)), (2, target.into()), tables_bound(), (10, "tmp:phys".into())];
    if let Some(luts) = luts {
        bind.push((3, luts));
    }
    if let Some(df) = dark.depth.as_ref().filter(|_| dark.request.depth_sculpt > 0.0) {
        let maps = program.upload(format!("phys:dprint:{}", df.id), &df.print_maps[..], false);
        bind.push((8, maps));
    }
    program.passes.push(Pass { entry, params, bind, groups: groups(r) });
    program
}

fn darkroom_srgb8_parameters(dark: &Darkroom, meter: PrintMeter, frame: Size) -> Vec<f32> {
    let space = lightcraft_engine::pipeline::OutputSpace::Srgb;
    let lut = lightcraft_engine::pipeline::finish::srgb_lut();
    dark_pack::pack_finish_srgb8(dark, meter, frame, space.from_working(), space.luma(), lut)
}

pub fn darkroom_finish_into(dark: &Darkroom, textured: &Textured, meter: PrintMeter, out: &mut [[f32; 3]]) -> bool {
    let r = textured.region;
    if !textured.gpu || out.len() != r.w * r.h {
        return false;
    }
    let phys = dark_pack::pack_finish(dark, meter, textured.frame);
    let mut program = darkroom_finish_program(dark, textured, &phys, PrintOutput::Linear);
    program.reads.push(Read { buffer: "tmp:toned".into(), into: ReadInto::Float(out.as_flattened_mut()) });
    program.run()
}

pub fn darkroom_finish_srgb8_into(dark: &Darkroom, textured: &Textured, meter: PrintMeter, out: &mut [[u8; 4]]) -> bool {
    let r = textured.region;
    if !textured.gpu || out.len() != r.w * r.h {
        return false;
    }
    let phys = darkroom_srgb8_parameters(dark, meter, textured.frame);
    let mut program = darkroom_finish_program(dark, textured, &phys, PrintOutput::Srgb8 { stride: r.w });
    program.reads.push(Read { buffer: "tmp:srgb8".into(), into: ReadInto::Bytes(out.as_flattened_mut()) });
    program.run()
}

pub fn darkroom_finish_srgb8_present(dark: &Darkroom, textured: &Textured, meter: PrintMeter) -> Option<(u64, Vec<u32>)> {
    darkroom_finish_srgb8_present_overlaid(dark, textured, meter, None)
}

pub(crate) fn darkroom_finish_srgb8_present_overlaid(dark: &Darkroom, textured: &Textured, meter: PrintMeter, overlay: Option<&MaskOverlay<'_>>) -> Option<(u64, Vec<u32>)> {
    let r = textured.region;
    if !textured.gpu || !present_supported() || r.w == 0 || r.h == 0 {
        return None;
    }
    let stride = align_row_pixels(r.w);
    let phys = darkroom_srgb8_parameters(dark, meter, textured.frame);
    darkroom_finish_program(dark, textured, &phys, PrintOutput::Srgb8 { stride }).present_srgb8(r, stride, overlay)
}

const DEVELOP_LOG: u32 = 1;
const DEVELOP_CLARITY: u32 = 2;
const DEVELOP_TEXTURE: u32 = 4;
const DEVELOP_DARK: u32 = 8;
const RESIDENT_NAMES: usize = 16;

type Held = Vec<(String, Weak<dyn Any + Send + Sync>)>;

// why: a resident plane is named for the allocation it came from, so the GPU skips uploading it again while it is
// unchanged; a weak reference to that allocation is held for as long as a buffer may hold its name, so the address
// is never handed to another plane in the meantime
static RESIDENT: Mutex<Vec<(String, Weak<dyn Any + Send + Sync>)>> = Mutex::new(Vec::new());

pub fn develops_on_gpu() -> bool {
    installed() && lightcraft_engine::pipeline::libm::matches_platform()
}

fn libm_words() -> &'static [u32] {
    static WORDS: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    WORDS.get_or_init(lightcraft_engine::pipeline::libm::words)
}

fn resident<'a, T: Any + Send + Sync>(program: &mut Program<'a>, held: &mut Held, role: &str, planes: &ScenePlanes, plane: &Arc<T>, words: Words<'a>) -> String {
    let name = format!("dev:{role}:{}x{}", planes.width, planes.height);
    let id = format!("{role}@{:x}", Arc::as_ptr(plane) as *const () as usize);
    program.buffers.push(Buffer { name: name.clone(), words: words.len(), upload: Some(Block { id, words }), pack: false });
    let any: Arc<dyn Any + Send + Sync> = plane.clone();
    held.push((name.clone(), Arc::downgrade(&any)));
    name
}

fn settle_resident(held: Held, ran: bool) -> bool {
    let Ok(mut registry) = RESIDENT.lock() else { return false };
    for (name, plane) in held {
        registry.retain(|(n, _)| *n != name);
        if ran {
            registry.push((name, plane));
        } else {
            bridge::forget(&name);
        }
    }
    while registry.len() > RESIDENT_NAMES {
        let (name, _) = registry.remove(0);
        bridge::forget(&name);
    }
    ran
}

fn develop_words(planes: &ScenePlanes, flags: u32, row_stride: usize, floor: f32) -> Vec<u32> {
    let p = &planes.scene;
    let mut w = vec![0u32; 88];
    w[1] = flags;
    w[8..12].copy_from_slice(&[0, 0, planes.width as u32, planes.height as u32]);
    w[12..16].copy_from_slice(&[0, 0, row_stride as u32, 0]);
    let floats = [p.gain, p.ev, p.highlights, p.shadows, p.clarity, p.texture, p.dehaze, p.sharpen, p.sharpen_mask, p.air, p.air_pre, floor];
    for (k, v) in floats.iter().enumerate() {
        w[24 + k] = v.to_bits();
    }
    w
}

fn develop_bindings<'a>(program: &mut Program<'a>, held: &mut Held, planes: &'a ScenePlanes) -> (Vec<(u32, String)>, u32) {
    let mut bind = vec![(1, resident(program, held, "img", planes, &planes.img, Words::from(planes.img.data.as_slice())))];
    bind.push((5, program.upload("dev:libm".into(), libm_words(), false)));
    let mut flags = 0;
    let optional = [
        (6, "log", planes.log_l.as_ref(), DEVELOP_LOG),
        (12, "base", planes.base.as_ref(), 0),
        (13, "clarity", planes.clarity.as_ref(), DEVELOP_CLARITY),
        (14, "texture", planes.texture.as_ref(), DEVELOP_TEXTURE),
        (15, "dark", planes.dark.as_ref(), DEVELOP_DARK),
    ];
    for (binding, role, plane, flag) in optional {
        if let Some(plane) = plane {
            bind.push((binding, resident(program, held, role, planes, plane, Words::from(plane.data.as_slice()))));
            flags |= flag;
        }
    }
    (bind, flags)
}

fn develop_groups(planes: &ScenePlanes) -> [usize; 2] {
    [planes.width.div_ceil(GROUP), planes.height.div_ceil(GROUP)]
}

pub(crate) fn developed_scene(planes: &ScenePlanes, region: Region) -> Option<Scene> {
    let (w, h) = (planes.width, planes.height);
    if !develops_on_gpu() || w * h == 0 || (region.w, region.h) != (w, h) || [region.x, region.y] != planes.origin {
        return None;
    }
    let id = next_id();
    let name = format!("scene:{id}");
    let mut rgb = vec![[0.0f32; 3]; w * h];
    let mut held = Held::new();
    let mut program = Program::default();
    let (mut bind, flags) = develop_bindings(&mut program, &mut held, planes);
    program.buffer(&name, w * h * 3);
    bind.push((2, name.clone()));
    program.passes.push(Pass { entry: "developScene", params: develop_words(planes, flags, 0, 0.0), bind, groups: develop_groups(planes) });
    program.reads.push(Read { buffer: name.clone(), into: ReadInto::Float(rgb.as_flattened_mut()) });
    program.made.push(Made { buffer: name.clone(), id: name });
    let ran = settle_resident(held, program.run());
    let frame = Size { w: planes.frame[0], h: planes.frame[1] };
    ran.then(|| Scene { id, region, frame, rgb, masks: Some(Arc::new(Vec::new())) })
}

fn develop_srgb8_program<'a>(program: &mut Program<'a>, held: &mut Held, planes: &'a ScenePlanes, display: &'a DisplayParams, pack: Option<&'a [f32]>, row_stride: usize) {
    let (mut bind, flags) = develop_bindings(program, held, planes);
    program.buffer("dev:tone", display.tone.len() + display.chroma.len());
    program.writes.push(Write { buffer: "dev:tone", offset: 0, block: Block::of("tone", &display.tone[..]) });
    program.writes.push(Write { buffer: "dev:tone", offset: display.tone.len(), block: Block::of("chroma", &display.chroma[..]) });
    let phys = program.srgb_lut(pack);
    program.buffer("tmp:srgb8", row_stride * planes.height);
    bind.extend([(4, "dev:tone".to_string()), (10, phys), (2, "tmp:srgb8".to_string())]);
    let params = develop_words(planes, flags, row_stride, display.floor);
    program.passes.push(Pass { entry: "developSrgb8", params, bind, groups: develop_groups(planes) });
}

pub(crate) fn developed_srgb8_into(planes: &ScenePlanes, out: &mut [[u8; 4]]) -> bool {
    let Some(display) = planes.display.as_ref() else { return false };
    if !develops_on_gpu() || out.len() != planes.width * planes.height || out.is_empty() {
        return false;
    }
    let pack = display.curves.as_ref().map(srgb_lut_pack_with_curves);
    let mut held = Held::new();
    let mut program = Program::default();
    develop_srgb8_program(&mut program, &mut held, planes, display, pack.as_deref(), planes.width);
    program.reads.push(Read { buffer: "tmp:srgb8".into(), into: ReadInto::Bytes(out.as_flattened_mut()) });
    settle_resident(held, program.run())
}

pub(crate) fn developed_srgb8_present(planes: &ScenePlanes) -> Option<(u64, Vec<u32>)> {
    let display = planes.display.as_ref()?;
    let (w, h) = (planes.width, planes.height);
    if !develops_on_gpu() || !present_supported() || w * h == 0 {
        return None;
    }
    let row_stride = align_row_pixels(w);
    let pack = display.curves.as_ref().map(srgb_lut_pack_with_curves);
    let mut held = Held::new();
    let mut program = Program::default();
    develop_srgb8_program(&mut program, &mut held, planes, display, pack.as_deref(), row_stride);
    let result = program.present_srgb8(local(w, h), row_stride, None);
    if settle_resident(held, result.is_some()) { result } else { None }
}

pub use bridge::{Runner, enabled, install, installed, present_supported, set_enabled};

mod bridge {
    use std::sync::OnceLock;

    use super::{Block, Program};

    pub trait Runner: Send + Sync {
        fn run(&self, program: Program<'_>) -> bool;
        fn upload(&self, block: Block<'_>);
        fn forget(&self, _name: &str) {}
        fn present_supported(&self) -> bool {
            false
        }
    }

    static RUNNER: OnceLock<Box<dyn Runner>> = OnceLock::new();
    static GPU_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

    pub fn install(runner: Box<dyn Runner>) -> bool {
        RUNNER.set(runner).is_ok()
    }

    pub fn set_enabled(on: bool) {
        GPU_ENABLED.store(on, std::sync::atomic::Ordering::Release);
    }

    pub fn enabled() -> bool {
        GPU_ENABLED.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn installed() -> bool {
        enabled() && RUNNER.get().is_some()
    }

    pub fn present_supported() -> bool {
        enabled() && RUNNER.get().is_some_and(|r| r.present_supported())
    }

    pub fn run(program: Program<'_>) -> bool {
        enabled() && RUNNER.get().is_some_and(|r| r.run(program))
    }

    pub fn upload(block: Block<'_>) {
        if enabled() && let Some(r) = RUNNER.get() {
            r.upload(block);
        }
    }

    pub fn forget(name: &str) {
        if let Some(r) = RUNNER.get() {
            r.forget(name);
        }
    }
}
