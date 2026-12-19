use miniz_oxide::deflate::core::{CompressorOxide, TDEFLFlush, TDEFLStatus, compress_to_output, create_comp_flags_from_zip_params};

const BAND_BYTES: usize = 1 << 20;
const ZLIB_FAST_HEADER: [u8; 2] = [0x78, 0x01];
const ADLER_MOD: u32 = 65_521;
const ADLER_SPAN: usize = 5_552;
const FILTER_KINDS: usize = 5;

#[derive(Clone, Copy)]
struct Adler {
    a: u32,
    b: u32,
}

impl Adler {
    fn new() -> Adler {
        Adler { a: 1, b: 0 }
    }

    fn update(&mut self, data: &[u8]) {
        for span in data.chunks(ADLER_SPAN) {
            for &v in span {
                self.a += u32::from(v);
                self.b += self.a;
            }
            self.a %= ADLER_MOD;
            self.b %= ADLER_MOD;
        }
    }

    fn value(self) -> u32 {
        (self.b << 16) | self.a
    }
}

fn adler_combine(first: u32, second: u32, second_len: usize) -> u32 {
    let m = u64::from(ADLER_MOD);
    let rem = second_len as u64 % m;
    let (a1, b1) = (u64::from(first & 0xFFFF), u64::from(first >> 16));
    let (a2, b2) = (u64::from(second & 0xFFFF), u64::from(second >> 16));
    let a = (a1 + a2 + m - 1) % m;
    let b = (rem * a1 % m + b1 + b2 + m - rem) % m;
    ((b << 16) | a) as u32
}

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (ia, ib, ic) = (i16::from(a), i16::from(b), i16::from(c));
    let (pa, pb, pc) = ((ib - ic).abs(), (ia - ic).abs(), (ia + ib - 2 * ic).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn filter_row(kind: usize, bpp: usize, prev: &[u8], cur: &[u8], out: &mut [u8]) {
    let head = bpp.min(cur.len());
    match kind {
        0 => out.copy_from_slice(cur),
        1 => {
            out[..head].copy_from_slice(&cur[..head]);
            for ((o, &c), &l) in out[head..].iter_mut().zip(&cur[head..]).zip(cur) {
                *o = c.wrapping_sub(l);
            }
        }
        2 => {
            for ((o, &c), &p) in out.iter_mut().zip(cur).zip(prev) {
                *o = c.wrapping_sub(p);
            }
        }
        3 => {
            for i in 0..head {
                out[i] = cur[i].wrapping_sub(prev[i] / 2);
            }
            for (((o, &c), &up), &l) in out[head..].iter_mut().zip(&cur[head..]).zip(&prev[head..]).zip(cur) {
                *o = c.wrapping_sub(((u16::from(l) + u16::from(up)) / 2) as u8);
            }
        }
        _ => {
            for i in 0..head {
                out[i] = cur[i].wrapping_sub(prev[i]);
            }
            for ((((o, &c), &up), &l), &ul) in out[head..].iter_mut().zip(&cur[head..]).zip(&prev[head..]).zip(cur).zip(prev) {
                *o = c.wrapping_sub(paeth(l, up, ul));
            }
        }
    }
}

fn signed_cost(row: &[u8]) -> u64 {
    row.iter().map(|&v| u64::from((v as i8).unsigned_abs())).sum()
}

struct RowFilter {
    bpp: usize,
    candidate: Vec<u8>,
    best: Vec<u8>,
}

impl RowFilter {
    fn new(row_len: usize, bpp: usize) -> RowFilter {
        RowFilter { bpp, candidate: vec![0; row_len + 1], best: vec![0; row_len + 1] }
    }

    fn adaptive(&mut self, prev: &[u8], cur: &[u8]) -> &[u8] {
        let mut best_cost = u64::MAX;
        for kind in 0..FILTER_KINDS {
            self.candidate[0] = kind as u8;
            filter_row(kind, self.bpp, prev, cur, &mut self.candidate[1..]);
            let cost = signed_cost(&self.candidate[1..]);
            if cost < best_cost {
                best_cost = cost;
                std::mem::swap(&mut self.candidate, &mut self.best);
            }
        }
        &self.best
    }
}

struct Band {
    deflated: Vec<u8>,
    adler: u32,
    filtered_len: usize,
}

fn deflate_band(rows: std::ops::Range<usize>, row_len: usize, bpp: usize, last: bool, fill_row: &(impl Fn(usize, &mut [u8]) + Sync)) -> std::io::Result<Band> {
    let mut compressor = CompressorOxide::new(create_comp_flags_from_zip_params(1, -15, 0));
    let mut deflated = Vec::with_capacity(rows.len() * row_len / 2);
    let (mut prev, mut cur) = (vec![0u8; row_len], vec![0u8; row_len]);
    if rows.start > 0 {
        fill_row(rows.start - 1, &mut prev);
    }
    let mut filter = RowFilter::new(row_len, bpp);
    let mut adler = Adler::new();
    let mut filtered_len = 0;
    let mut push = |data: &[u8], flush: TDEFLFlush| -> std::io::Result<()> {
        let (status, _) = compress_to_output(&mut compressor, data, flush, |out| {
            deflated.extend_from_slice(out);
            true
        });
        match status {
            TDEFLStatus::Okay | TDEFLStatus::Done => Ok(()),
            _ => Err(std::io::Error::other("deflate failed")),
        }
    };
    for y in rows {
        fill_row(y, &mut cur);
        let filtered = filter.adaptive(&prev, &cur);
        adler.update(filtered);
        filtered_len += filtered.len();
        push(filtered, TDEFLFlush::None)?;
        std::mem::swap(&mut prev, &mut cur);
    }
    push(&[], if last { TDEFLFlush::Finish } else { TDEFLFlush::Sync })?;
    Ok(Band { deflated, adler: adler.value(), filtered_len })
}

pub(crate) fn zlib_image_data(height: usize, row_len: usize, bpp: usize, fill_row: impl Fn(usize, &mut [u8]) + Sync) -> std::io::Result<Vec<u8>> {
    let rows_per_band = (BAND_BYTES / row_len.max(1)).max(1);
    let band_count = height.div_ceil(rows_per_band).max(1);
    let band = |b: usize| {
        let rows = b * rows_per_band..((b + 1) * rows_per_band).min(height);
        deflate_band(rows, row_len, bpp, b + 1 == band_count, &fill_row)
    };
    #[cfg(feature = "parallel")]
    let bands: std::io::Result<Vec<Band>> = {
        use rayon::prelude::*;
        (0..band_count).into_par_iter().map(band).collect()
    };
    #[cfg(not(feature = "parallel"))]
    let bands: std::io::Result<Vec<Band>> = (0..band_count).map(band).collect();
    let bands = bands?;
    let mut out = Vec::with_capacity(bands.iter().map(|b| b.deflated.len()).sum::<usize>() + 6);
    out.extend_from_slice(&ZLIB_FAST_HEADER);
    let mut adler = Adler::new().value();
    for b in &bands {
        out.extend_from_slice(&b.deflated);
        adler = adler_combine(adler, b.adler, b.filtered_len);
    }
    out.extend_from_slice(&adler.to_be_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..len)
            .map(|i| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if i % 7 < 4 { (i % 251) as u8 } else { (s >> 24) as u8 }
            })
            .collect()
    }

    #[test]
    fn combined_adler_matches_one_pass() {
        let data = noise(200_003, 9);
        let mut whole = Adler::new();
        whole.update(&data);
        for split in [0, 1, 5_552, 77_777, 200_003] {
            let (a, b) = data.split_at(split);
            let (mut first, mut second) = (Adler::new(), Adler::new());
            first.update(a);
            second.update(b);
            assert_eq!(adler_combine(first.value(), second.value(), b.len()), whole.value(), "split {split}");
        }
    }

    #[test]
    fn stream_inflates_to_the_filtered_rows() {
        for (height, row_len, bpp) in [(1usize, 3usize, 3usize), (7, 61, 3), (900, 1_501, 4), (2_300, 1_024, 6), (3, 2, 2)] {
            let raw = noise(height * row_len, (height * row_len) as u32);
            let fill = |y: usize, out: &mut [u8]| out.copy_from_slice(&raw[y * row_len..(y + 1) * row_len]);
            let stream = zlib_image_data(height, row_len, bpp, fill).unwrap();
            let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(&stream).unwrap();
            assert_eq!(inflated.len(), height * (row_len + 1));
            let mut prev = vec![0u8; row_len];
            for (y, line) in inflated.chunks_exact(row_len + 1).enumerate() {
                let mut expected = vec![0u8; row_len];
                filter_row(line[0] as usize, bpp, &prev, &raw[y * row_len..(y + 1) * row_len], &mut expected);
                assert_eq!(&line[1..], &expected[..], "row {y}");
                prev.copy_from_slice(&raw[y * row_len..(y + 1) * row_len]);
            }
        }
    }
}
