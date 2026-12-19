//! Filmlab: a lossless-JPEG frame with restart markers, decoded in parallel with the same result bit for bit.
//!
//! why: every restart interval starts its Huffman stream afresh after an `RSTn` marker, so the intervals' differences
//! decode at the same time. [`super::decode_serial`] meets interval `k` after the `k`th marker of the stream, since its
//! reader never reads past a marker and `restart` skips to the next `RSTn`; this path cuts the stream there too. The
//! samples are then rebuilt from the differences as the serial decoder sums them, each interval on its own when the
//! intervals are whole rows (the rows above an interval's first row are never read then), each row on its own after
//! the first column for predictor 1 (which reads the row above only there), otherwise in one pass.
//! An interval with an invalid code, too few markers, or a stream that runs out returns `None`, and the frame is
//! decoded serially, errors and all.

use super::{BitReader, Header, Huffman, diff_value, predicted};
use rayon::prelude::*;

const SCAN_BYTES: usize = 1 << 20;
const OVERRUN_BITS: u32 = 64 * 8;

pub(super) fn decode(h: &Header, entropy: &[u8], tables: &[&Huffman], total: usize) -> Option<Vec<u16>> {
    let (w, ht, nc) = (h.width, h.height, h.comps.len());
    let interval = h.restart;
    let pixels = w.checked_mul(ht)?;
    if interval == 0 || h.predictor == 8 || pixels.checked_mul(nc)? != total || tables.len() != nc || pixels <= interval {
        return None;
    }
    let intervals = pixels.div_ceil(interval);
    let markers = restart_markers(entropy);
    let starts: Vec<usize> = std::iter::once(0).chain(markers.iter().map(|&m| m + 2)).take(intervals).collect();
    if starts.len() < intervals {
        return None;
    }
    let mut out = vec![0u16; total];
    let decoded = out.par_chunks_mut(interval * nc).zip(&starts).all(|(samples, &start)| differences(&entropy[start..], tables, samples));
    if !decoded {
        return None;
    }
    let init = 1i32 << (h.precision - h.pt - 1);
    if interval.is_multiple_of(w) {
        out.par_chunks_mut(interval * nc).for_each(|samples| rebuild(samples, w, nc, h.predictor, interval, init));
    } else if h.predictor == 1 {
        rebuild_from_the_left(&mut out, w, nc, interval, init);
    } else {
        rebuild(&mut out, w, nc, h.predictor, interval, init);
    }
    if h.pt > 0 {
        out.par_iter_mut().for_each(|v| *v <<= h.pt);
    }
    Some(out)
}

fn restart_markers(stream: &[u8]) -> Vec<usize> {
    let firsts = stream.len().saturating_sub(1);
    (0..firsts.div_ceil(SCAN_BYTES))
        .into_par_iter()
        .flat_map_iter(|k| {
            let span = k * SCAN_BYTES..((k + 1) * SCAN_BYTES).min(firsts);
            span.filter(|&p| stream[p] == 0xff && (0xd0..=0xd7).contains(&stream[p + 1]))
        })
        .collect()
}

fn differences(stream: &[u8], tables: &[&Huffman], samples: &mut [u16]) -> bool {
    let mut bits = BitReader::new(stream);
    for (sample, table) in samples.iter_mut().zip(tables.iter().cycle()) {
        let Ok(ssss) = table.decode(&mut bits) else {
            return false;
        };
        *sample = diff_value(&mut bits, ssss) as u16;
    }
    bits.overrun <= OVERRUN_BITS
}

fn rebuild(samples: &mut [u16], w: usize, nc: usize, predictor: u8, interval: usize, init: i32) {
    let row_len = w * nc;
    let mut first_line = true;
    for y in 0..samples.len() / row_len {
        let (above, rest) = samples.split_at_mut(y * row_len);
        let row = &mut rest[..row_len];
        let prev = if y > 0 { &above[(y - 1) * row_len..] } else { &[][..] };
        for x in 0..w {
            let reset = (y * w + x).is_multiple_of(interval);
            first_line |= reset;
            for c in 0..nc {
                let i = x * nc + c;
                let p = if reset {
                    init
                } else if first_line {
                    if x == 0 { prev.get(i).map_or(init, |&v| i32::from(v)) } else { i32::from(row[i - nc]) }
                } else if x == 0 || predictor == 0 {
                    if predictor == 0 { 0 } else { i32::from(prev[i]) }
                } else {
                    predicted(predictor, i32::from(row[i - nc]), i32::from(prev[i]), i32::from(prev[i - nc]))
                };
                row[i] = ((p + i32::from(row[i])) & 0xffff) as u16;
            }
        }
        first_line = false;
    }
}

fn rebuild_from_the_left(samples: &mut [u16], w: usize, nc: usize, interval: usize, init: i32) {
    let row_len = w * nc;
    let add = |p: i32, difference: u16| ((p + i32::from(difference)) & 0xffff) as u16;
    for y in 0..samples.len() / row_len {
        let reset = (y * w).is_multiple_of(interval);
        for c in 0..nc {
            let i = y * row_len + c;
            let p = if reset { init } else { i32::from(samples[i - row_len]) };
            samples[i] = add(p, samples[i]);
        }
    }
    samples.par_chunks_mut(row_len).enumerate().for_each(|(y, row)| {
        for x in 1..w {
            let reset = (y * w + x).is_multiple_of(interval);
            for c in 0..nc {
                let i = x * nc + c;
                let p = if reset { init } else { i32::from(row[i - nc]) };
                row[i] = add(p, row[i]);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::super::{decode_serial, encode, parse_header};
    use super::*;

    fn noise(n: usize, bits: u32, seed: u64) -> Vec<u16> {
        let mut s = seed;
        (0..n)
            .map(|i| {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let smooth = ((i % 193) as u32 * 53) % (1 << bits);
                let jitter = ((s >> 33) as u32) % 512;
                ((smooth + jitter) % (1 << bits)) as u16
            })
            .collect()
    }

    fn both(stream: &[u8]) -> (Option<Vec<u16>>, Result<Vec<u16>, crate::RawError>) {
        let h = parse_header(stream).unwrap();
        let entropy = &stream[h.scan_start..];
        let tables: Vec<&Huffman> = h.table_for.iter().map(|&t| h.tables[t].as_ref().unwrap()).collect();
        let total = h.width * h.height * h.comps.len();
        (decode(&h, entropy, &tables, total), decode_serial(&h, entropy, &tables, total))
    }

    #[test]
    fn every_predictor_layout_and_interval_matches_the_serial_decoder() {
        for (w, h) in [(1usize, 9usize), (13, 7), (64, 33), (127, 61)] {
            for nc in 1..=4usize {
                for predictor in 1..=7u8 {
                    for interval in [1, 2, 7, w, w + 3, 2 * w, 3 * w - 1, w * h - 1] {
                        let bits = [8u8, 12, 14, 16][(w + nc + predictor as usize) % 4];
                        let data = noise(w * h * nc, u32::from(bits), (w * 131 + nc * 17 + interval) as u64);
                        let stream = encode(&data, w, h, nc, bits, predictor, interval);
                        let (parallel, serial) = both(&stream);
                        let serial = serial.unwrap();
                        assert_eq!(serial, data);
                        if interval > 0 && interval < w * h {
                            assert_eq!(parallel.as_ref(), Some(&serial), "{w}x{h} nc {nc} predictor {predictor} interval {interval}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_large_frame_of_whole_row_intervals_matches_the_serial_decoder() {
        let (w, h, nc) = (1531usize, 517usize, 2usize);
        let data = noise(w * h * nc, 14, 7);
        for interval in [w, 4 * w, w / 2 + 1] {
            let stream = encode(&data, w, h, nc, 14, 1, interval);
            let (parallel, serial) = both(&stream);
            assert_eq!(parallel.unwrap(), serial.unwrap(), "interval {interval}");
        }
    }

    #[test]
    fn damaged_streams_fall_back_or_match_the_serial_decoder() {
        let (w, h, nc) = (40usize, 23usize, 2usize);
        let data = noise(w * h * nc, 12, 3);
        let stream = encode(&data, w, h, nc, 12, 4, w);
        let start = parse_header(&stream).unwrap().scan_start;
        for cut in (start..stream.len()).step_by(17) {
            let mut damaged = stream.clone();
            damaged.truncate(cut);
            let (parallel, serial) = both(&damaged);
            if let Some(parallel) = parallel {
                assert_eq!(Ok(parallel), serial, "cut at {cut}");
            }
            let mut flipped = stream.clone();
            flipped[cut] ^= 0x5a;
            let (parallel, serial) = both(&flipped);
            if let Some(parallel) = parallel {
                assert_eq!(Ok(parallel), serial, "flipped at {cut}");
            }
        }
    }
}
