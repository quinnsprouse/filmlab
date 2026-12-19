use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use filmlab_engine::core;

const NEW_SUBFILE_TYPE: u16 = 254;
const PHOTOMETRIC: u16 = 262;
const SUB_IFDS: u16 = 330;
const EXIF_IFD: u16 = 34665;
const GPS_IFD: u16 = 34853;
const INTEROP_IFD: u16 = 40965;
const PHOTOMETRIC_MASK: u32 = 52527;
const SUBFILE_SEMANTIC_MASK: u32 = 0x10004;
const TYPE_SHORT: u16 = 3;
const TYPE_LONG: u16 = 4;
const TYPE_IFD: u16 = 13;
const ENTRY_LEN: usize = 12;
const MAX_IFDS: usize = 64;
const MAX_ENTRIES: usize = 4096;
const MAX_SUB_IFDS: usize = 64;
const METADATA_PREFIX: usize = 1 << 20;
const TIFF_MAGIC: [[u8; 4]; 4] = [*b"II*\0", *b"MM\0*", *b"II+\0", *b"MM\0+"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbeddedMasks {
    Absent,
    Present,
    Unknown,
}

#[derive(Debug, PartialEq)]
enum Scan {
    NotTiff,
    Tiff { masks: bool },
    Unreadable,
}

pub fn embedded_masks(path: &Path) -> EmbeddedMasks {
    let Ok(file) = File::open(path) else { return EmbeddedMasks::Unknown };
    match scan(&file) {
        Scan::NotTiff => EmbeddedMasks::Absent,
        Scan::Tiff { masks: true } => EmbeddedMasks::Present,
        Scan::Tiff { masks: false } => EmbeddedMasks::Absent,
        Scan::Unreadable => EmbeddedMasks::Unknown,
    }
}

pub fn focal_length_35mm(path: &Path) -> Result<Option<f32>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    if has_tiff_magic(&file) {
        return core::focal_length_35mm_of_file(path).map_err(|e| e.to_string());
    }
    let head = read_prefix(&file, METADATA_PREFIX).map_err(|e| e.to_string())?;
    if let Some(mm) = core::focal_length_35mm(&head) {
        return Ok(Some(mm));
    }
    let whole_file_is_head = file.metadata().is_ok_and(|m| m.len() <= head.len() as u64);
    if whole_file_is_head {
        return Ok(None);
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(core::focal_length_35mm(&bytes))
}

fn has_tiff_magic(file: &File) -> bool {
    let mut head = [0u8; 4];
    file.read_exact_at(&mut head, 0).is_ok() && TIFF_MAGIC.contains(&head)
}

fn read_at(file: &File, at: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    file.read_exact_at(&mut buf, at)?;
    Ok(buf)
}

fn read_prefix(file: &File, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        match file.read_at(&mut buf[filled..], filled as u64)? {
            0 => break,
            n => filled += n,
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    value: [u8; 4],
}

struct Directory<'a> {
    file: &'a File,
    big_endian: bool,
}

impl Directory<'_> {
    fn u16(&self, b: [u8; 2]) -> u16 {
        if self.big_endian { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) }
    }

    fn u32(&self, b: [u8; 4]) -> u32 {
        if self.big_endian { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
    }

    fn entry(&self, raw: &[u8; ENTRY_LEN]) -> Entry {
        Entry {
            tag: self.u16([raw[0], raw[1]]),
            kind: self.u16([raw[2], raw[3]]),
            count: self.u32([raw[4], raw[5], raw[6], raw[7]]),
            value: [raw[8], raw[9], raw[10], raw[11]],
        }
    }

    fn inline_u32(&self, e: &Entry) -> Option<u32> {
        match (e.kind, e.count) {
            (TYPE_SHORT, 1) => Some(u32::from(self.u16([e.value[0], e.value[1]]))),
            (TYPE_LONG | TYPE_IFD, 1) => Some(self.u32(e.value)),
            _ => None,
        }
    }

    fn sub_ifds(&self, e: &Entry) -> io::Result<Vec<u64>> {
        if !matches!(e.kind, TYPE_LONG | TYPE_IFD) {
            return Ok(Vec::new());
        }
        let count = e.count as usize;
        if count <= 1 {
            return Ok(self.inline_u32(e).map(u64::from).into_iter().collect());
        }
        if count > MAX_SUB_IFDS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many sub IFDs"));
        }
        let raw = read_at(self.file, u64::from(self.u32(e.value)), count * 4)?;
        Ok(raw.as_chunks::<4>().0.iter().map(|b| u64::from(self.u32(*b))).collect())
    }
}

fn scan(file: &File) -> Scan {
    let mut head = [0u8; 8];
    if file.read_exact_at(&mut head, 0).is_err() {
        return Scan::NotTiff;
    }
    let big_endian = match &head[..2] {
        b"II" => false,
        b"MM" => true,
        _ => return Scan::NotTiff,
    };
    let dir = Directory { file, big_endian };
    if dir.u16([head[2], head[3]]) != 42 {
        return Scan::Unreadable;
    }
    match walk(&dir, u64::from(dir.u32([head[4], head[5], head[6], head[7]]))) {
        Ok(masks) => Scan::Tiff { masks },
        Err(_) => Scan::Unreadable,
    }
}

fn walk(dir: &Directory<'_>, first: u64) -> io::Result<bool> {
    let mut masks = false;
    let mut pending = vec![first];
    let mut seen: Vec<u64> = Vec::new();
    while let Some(offset) = pending.pop() {
        if offset == 0 || seen.contains(&offset) {
            continue;
        }
        if seen.len() >= MAX_IFDS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many IFDs"));
        }
        seen.push(offset);
        let count_raw = read_at(dir.file, offset, 2)?;
        let count = usize::from(dir.u16([count_raw[0], count_raw[1]]));
        if count > MAX_ENTRIES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "IFD too large"));
        }
        let table = read_at(dir.file, offset + 2, count * ENTRY_LEN + 4)?;
        let (entries, next) = table.split_at(count * ENTRY_LEN);
        for raw in entries.as_chunks::<ENTRY_LEN>().0 {
            let e = dir.entry(raw);
            match e.tag {
                NEW_SUBFILE_TYPE if dir.inline_u32(&e) == Some(SUBFILE_SEMANTIC_MASK) => masks = true,
                PHOTOMETRIC if dir.inline_u32(&e) == Some(PHOTOMETRIC_MASK) => masks = true,
                SUB_IFDS => pending.extend(dir.sub_ifds(&e)?),
                EXIF_IFD | GPS_IFD | INTEROP_IFD => pending.extend(dir.inline_u32(&e).map(u64::from)),
                _ => {}
            }
        }
        pending.push(u64::from(dir.u32([next[0], next[1], next[2], next[3]])));
    }
    Ok(masks)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XMP: u16 = 700;
    const FOCAL_LENGTH_35MM: u16 = 41989;

    struct TiffBuilder {
        big_endian: bool,
        bytes: Vec<u8>,
    }

    impl TiffBuilder {
        fn new(big_endian: bool) -> TiffBuilder {
            let mut bytes = if big_endian { b"MM".to_vec() } else { b"II".to_vec() };
            let mut b = TiffBuilder { big_endian, bytes: Vec::new() };
            bytes.extend(b.u16(42));
            bytes.extend([0u8; 4]);
            b.bytes = bytes;
            b
        }

        fn u16(&self, v: u16) -> [u8; 2] {
            if self.big_endian { v.to_be_bytes() } else { v.to_le_bytes() }
        }

        fn u32(&self, v: u32) -> [u8; 4] {
            if self.big_endian { v.to_be_bytes() } else { v.to_le_bytes() }
        }

        fn ifd(&mut self, entries: &[(u16, u16, u32, [u8; 4])]) -> u32 {
            let at = self.bytes.len() as u32;
            let count = self.u16(entries.len() as u16);
            self.bytes.extend(count);
            for &(tag, kind, n, value) in entries {
                let (t, k, c) = (self.u16(tag), self.u16(kind), self.u32(n));
                self.bytes.extend(t);
                self.bytes.extend(k);
                self.bytes.extend(c);
                self.bytes.extend(value);
            }
            self.bytes.extend([0u8; 4]);
            at
        }

        fn short(&self, v: u16) -> [u8; 4] {
            let s = self.u16(v);
            [s[0], s[1], 0, 0]
        }

        fn blob(&mut self, data: &[u8]) -> u32 {
            let at = self.bytes.len() as u32;
            self.bytes.extend_from_slice(data);
            at
        }

        fn finish(mut self, ifd0: u32) -> Vec<u8> {
            let first = self.u32(ifd0);
            self.bytes[4..8].copy_from_slice(&first);
            self.bytes
        }
    }

    fn photo(big_endian: bool, with_mask: bool, focal_in_exif: bool, xmp: Option<&str>) -> Vec<u8> {
        let mut b = TiffBuilder::new(big_endian);
        let subfile = if with_mask { SUBFILE_SEMANTIC_MASK } else { 1 };
        let sub_value = b.u32(subfile);
        let sub = b.ifd(&[(NEW_SUBFILE_TYPE, TYPE_LONG, 1, sub_value)]);
        let focal = b.short(50);
        let exif_entries: Vec<_> = focal_in_exif.then_some((FOCAL_LENGTH_35MM, TYPE_SHORT, 1, focal)).into_iter().collect();
        let exif = b.ifd(&exif_entries);
        let mut ifd0 = vec![(SUB_IFDS, TYPE_LONG, 1, b.u32(sub)), (EXIF_IFD, TYPE_LONG, 1, b.u32(exif))];
        if let Some(text) = xmp {
            let at = b.blob(text.as_bytes());
            ifd0.push((XMP, 7, text.len() as u32, b.u32(at)));
        }
        let first = b.ifd(&ifd0);
        b.finish(first)
    }

    fn on_disk(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("filmlab-header-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).expect("write test photo");
        path
    }

    #[test]
    fn masks_in_a_sub_ifd_are_found_in_either_byte_order() {
        for big_endian in [false, true] {
            let with = on_disk(&format!("mask-{big_endian}.dng"), &photo(big_endian, true, true, None));
            let without = on_disk(&format!("plain-{big_endian}.dng"), &photo(big_endian, false, true, None));
            assert_eq!(embedded_masks(&with), EmbeddedMasks::Present);
            assert_eq!(embedded_masks(&without), EmbeddedMasks::Absent);
            assert_eq!(focal_length_35mm(&with), Ok(Some(50.0)));
            let _ = std::fs::remove_file(with);
            let _ = std::fs::remove_file(without);
        }
    }

    #[test]
    fn focal_falls_back_to_the_xmp_packet() {
        let xmp = r#"<x:xmpmeta><rdf:Description exif:FocalLengthIn35mmFilm="28"/></x:xmpmeta>"#;
        let path = on_disk("xmp.dng", &photo(false, false, false, Some(xmp)));
        assert_eq!(focal_length_35mm(&path), Ok(Some(28.0)));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn non_tiff_files_hold_no_masks_and_broken_tiffs_are_unknown() {
        let jpeg = on_disk("photo.jpg", &[0xff, 0xd8, 0xff, 0xe0, 0, 16, b'J', b'F', b'I', b'F', 0, 1]);
        assert_eq!(embedded_masks(&jpeg), EmbeddedMasks::Absent);
        assert_eq!(focal_length_35mm(&jpeg), Ok(None));
        let _ = std::fs::remove_file(jpeg);
        let mut broken = photo(false, false, true, None);
        broken[4..8].copy_from_slice(&0x7fff_fff0u32.to_le_bytes());
        let broken = on_disk("broken.dng", &broken);
        assert_eq!(embedded_masks(&broken), EmbeddedMasks::Unknown);
        let _ = std::fs::remove_file(broken);
        let orf = on_disk("photo.orf", b"IIRO\x08\0\0\0");
        assert_eq!(embedded_masks(&orf), EmbeddedMasks::Unknown);
        let _ = std::fs::remove_file(orf);
    }

    #[test]
    fn real_photos_agree_with_the_engine() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let folders = [root.join("engine/tests/fixtures/.cache"), root.join(".scratch/mcp-photos")];
        let photos: Vec<_> = folders
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dng")))
            .collect();
        assert!(!photos.is_empty(), "run scripts/fixtures.sh");
        for photo in photos {
            let bytes = std::fs::read(&photo).expect("read photo");
            let masks = embedded_masks(&photo);
            assert_ne!(masks, EmbeddedMasks::Unknown, "{}", photo.display());
            if masks == EmbeddedMasks::Absent {
                assert!(core::embedded_semantics(&bytes).is_none(), "{}", photo.display());
            }
            assert_eq!(focal_length_35mm(&photo), Ok(core::focal_length_35mm(&bytes)), "{}", photo.display());
        }
    }

    #[test]
    fn a_directory_loop_ends() {
        let mut b = TiffBuilder::new(false);
        let first = b.ifd(&[]);
        let mut bytes = b.finish(first);
        let next_at = first as usize + 2;
        bytes[next_at..next_at + 4].copy_from_slice(&first.to_le_bytes());
        let path = on_disk("loop.dng", &bytes);
        assert_eq!(embedded_masks(&path), EmbeddedMasks::Absent);
        let _ = std::fs::remove_file(path);
    }
}
