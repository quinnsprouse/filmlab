use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use lightcraft_raw::sparse::{HeaderPlan, Ranges};

const MAX_DEPTH: usize = 8;
const MAX_DIRECTORIES: usize = 512;
const MAX_ENTRIES: u64 = 4_096;

const SUB_IFDS: u16 = 330;
const EXIF_IFD: u16 = 34_665;
const GPS_IFD: u16 = 34_853;
const INTEROP_IFD: u16 = 40_965;
const NEW_SUBFILE_TYPE: u16 = 254;
const PHOTOMETRIC: u16 = 262;
const STRIP_OFFSETS: u16 = 273;
const STRIP_BYTE_COUNTS: u16 = 279;
const TILE_OFFSETS: u16 = 324;
const TILE_BYTE_COUNTS: u16 = 325;
const PHOTOMETRIC_MASK: u64 = 52_527;
const SUBFILE_SEMANTIC_MASK: u64 = 0x1_0004;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pixels {
    None,
    SemanticMasks,
}

struct Entry {
    tag: u16,
    kind: u16,
    count: u64,
    at: u64,
}

struct Skeleton {
    file: File,
    bytes: Vec<u8>,
    little: bool,
    big: bool,
    pixels: Pixels,
    visited: HashSet<u64>,
}

fn type_size(kind: u16) -> Option<u64> {
    match kind {
        1 | 2 | 6 | 7 => Some(1),
        3 | 8 => Some(2),
        4 | 9 | 11 | 13 => Some(4),
        5 | 10 | 12 | 16 | 17 | 18 => Some(8),
        _ => None,
    }
}

impl Skeleton {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn fill(&mut self, start: u64, len: u64) -> io::Result<()> {
        let end = start.saturating_add(len).min(self.len());
        if start >= end {
            return Ok(());
        }
        self.file.seek(SeekFrom::Start(start))?;
        self.file.read_exact(&mut self.bytes[start as usize..end as usize])
    }

    fn uint(&self, at: u64, width: u64) -> Option<u64> {
        let at = usize::try_from(at).ok()?;
        let raw = self.bytes.get(at..at.checked_add(width as usize)?)?;
        let fold = |acc: u64, b: &u8| (acc << 8) | u64::from(*b);
        Some(if self.little { raw.iter().rev().fold(0, fold) } else { raw.iter().fold(0, fold) })
    }

    fn offset_width(&self) -> u64 {
        if self.big { 8 } else { 4 }
    }

    fn values(&self, e: &Entry) -> Vec<u64> {
        let Some(width) = type_size(e.kind).filter(|_| matches!(e.kind, 3 | 4 | 13 | 16 | 18)) else { return Vec::new() };
        let start = if width * e.count <= self.offset_width() { e.at } else { self.uint(e.at, self.offset_width()).unwrap_or(u64::MAX) };
        (0..e.count.min(MAX_ENTRIES * 64)).map_while(|i| self.uint(start.checked_add(i * width)?, width)).collect()
    }

    fn directory(&mut self, offset: u64, depth: usize) -> io::Result<u64> {
        if depth > MAX_DEPTH || self.visited.len() >= MAX_DIRECTORIES || !self.visited.insert(offset) {
            return Ok(0);
        }
        let (count_width, entry_width) = if self.big { (8, 20) } else { (2, 12) };
        self.fill(offset, count_width)?;
        let Some(declared) = self.uint(offset, count_width) else { return Ok(0) };
        let count = declared.min(MAX_ENTRIES);
        let table = offset.saturating_add(count_width);
        self.fill(table, count * entry_width + self.offset_width())?;
        let ow = self.offset_width();
        let mut entries = Vec::with_capacity(count as usize);
        for i in 0..count {
            let p = table.saturating_add(i * entry_width);
            let (Some(tag), Some(kind)) = (self.uint(p, 2), self.uint(p.saturating_add(2), 2)) else { break };
            let Some(count) = self.uint(p.saturating_add(4), ow) else { break };
            let entry = Entry { tag: tag as u16, kind: kind as u16, count, at: p.saturating_add(4 + ow) };
            if let Some(size) = type_size(entry.kind).and_then(|s| s.checked_mul(count))
                && size > ow
                && let Some(at) = self.uint(entry.at, ow)
            {
                self.fill(at, size)?;
            }
            entries.push(entry);
        }
        for e in entries.iter().filter(|e| matches!(e.tag, SUB_IFDS | EXIF_IFD | GPS_IFD | INTEROP_IFD)) {
            for child in self.values(e) {
                self.directory(child, depth + 1)?;
            }
        }
        if self.pixels == Pixels::SemanticMasks && self.is_mask(&entries) {
            self.fill_chunks(&entries, STRIP_OFFSETS, STRIP_BYTE_COUNTS)?;
            self.fill_chunks(&entries, TILE_OFFSETS, TILE_BYTE_COUNTS)?;
        }
        let next = if declared == count { self.uint(table.saturating_add(count * entry_width), ow).unwrap_or(0) } else { 0 };
        Ok(next)
    }

    fn first(&self, entries: &[Entry], tag: u16) -> Option<u64> {
        entries.iter().find(|e| e.tag == tag).and_then(|e| self.values(e).first().copied())
    }

    fn is_mask(&self, entries: &[Entry]) -> bool {
        self.first(entries, PHOTOMETRIC) == Some(PHOTOMETRIC_MASK) || self.first(entries, NEW_SUBFILE_TYPE) == Some(SUBFILE_SEMANTIC_MASK)
    }

    fn fill_chunks(&mut self, entries: &[Entry], offsets: u16, counts: u16) -> io::Result<()> {
        let list = |tag: u16| entries.iter().find(|e| e.tag == tag).map(|e| self.values(e)).unwrap_or_default();
        let (starts, lens) = (list(offsets), list(counts));
        for (start, len) in starts.into_iter().zip(lens) {
            self.fill(start, len)?;
        }
        Ok(())
    }
}

pub(crate) fn tiff_skeleton(path: &Path, pixels: Pixels) -> io::Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let len = usize::try_from(file.metadata()?.len()).map_err(io::Error::other)?;
    let mut head = [0u8; 16];
    let got = file.read(&mut head)?;
    let (little, big) = match &head[..got.min(4)] {
        [b'I', b'I', 42, 0] => (true, false),
        [b'M', b'M', 0, 42] => (false, false),
        [b'I', b'I', 43, 0] => (true, true),
        [b'M', b'M', 0, 43] => (false, true),
        _ => return Ok(None),
    };
    let mut skeleton = Skeleton { file, bytes: vec![0u8; len], little, big, pixels, visited: HashSet::new() };
    skeleton.fill(0, 16)?;
    let first_at = if big { 8 } else { 4 };
    let mut next = skeleton.uint(first_at, skeleton.offset_width()).unwrap_or(0);
    while next != 0 {
        next = skeleton.directory(next, 0)?;
    }
    Ok(Some(skeleton.bytes))
}

const OPENING_READ: u64 = 256 * 1024;
const MAX_PLAN_ROUNDS: usize = 64;

pub(crate) type Plan = fn(&[u8], &Ranges) -> HeaderPlan;

fn load(file: &mut File, bytes: &mut [u8], loaded: &mut Ranges, start: u64, end: u64) -> io::Result<()> {
    let end = end.min(bytes.len() as u64);
    if start >= end {
        return Ok(());
    }
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut bytes[start as usize..end as usize])?;
    loaded.insert(start, end);
    Ok(())
}

fn load_spans(file: &mut File, bytes: &mut [u8], loaded: &mut Ranges, wanted: &Ranges) -> io::Result<()> {
    for &(start, end) in wanted.spans() {
        load(file, bytes, loaded, start, end)?;
    }
    Ok(())
}

pub(crate) fn planned_bytes(path: &Path, plan: Plan) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut bytes = vec![0u8; usize::try_from(len).map_err(io::Error::other)?];
    let mut loaded = Ranges::new();
    load(&mut file, &mut bytes, &mut loaded, 0, OPENING_READ)?;
    for _ in 0..MAX_PLAN_ROUNDS {
        match plan(&bytes, &loaded) {
            HeaderPlan::Ready => return Ok(bytes),
            HeaderPlan::Need(wanted) => load_spans(&mut file, &mut bytes, &mut loaded, &wanted)?,
            HeaderPlan::Whole(_) => break,
        }
    }
    let rest = loaded.gaps(0, len);
    load_spans(&mut file, &mut bytes, &mut loaded, &rest)?;
    Ok(bytes)
}
