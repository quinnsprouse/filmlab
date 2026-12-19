use image::codecs::jpeg::JpegEncoder;
use image::{ImageBuffer, Rgba};
use rayon::prelude::*;

const MCU_ROWS: u32 = 8;
const MOST_RESTART_MCUS: u32 = u16::MAX as u32;
const FEWEST_BAND_ROWS: u32 = 64;
const SOF0: u8 = 0xC0;
const SOS: u8 = 0xDA;
const DRI: u8 = 0xDD;
const RST0: u8 = 0xD0;
const EOI: [u8; 2] = [0xFF, 0xD9];

struct Encoded {
    bytes: Vec<u8>,
    sof: usize,
    sos: usize,
    scan: usize,
}

impl Encoded {
    fn of(bytes: Vec<u8>) -> Option<Encoded> {
        let (mut at, mut sof) = (2, None);
        loop {
            let [0xFF, marker, hi, lo] = *bytes.get(at..at + 4)? else { return None };
            let end = at + 2 + usize::from(u16::from_be_bytes([hi, lo]));
            match marker {
                SOF0 => sof = Some(at),
                SOS => return (bytes.ends_with(&EOI) && end <= bytes.len() - EOI.len()).then_some(Encoded { sof: sof?, sos: at, scan: end, bytes }),
                _ => {}
            }
            at = end;
        }
    }

    fn entropy(&self) -> &[u8] {
        &self.bytes[self.scan..self.bytes.len() - EOI.len()]
    }
}

fn encode_band(rgba: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    let image: ImageBuffer<Rgba<u8>, &[u8]> = ImageBuffer::from_raw(width, height, rgba).ok_or("the frame's pixels don't fill its size")?;
    let mut out = Vec::with_capacity(rgba.len() / 8);
    JpegEncoder::new_with_quality(&mut out, quality).encode_image(&image).map_err(|e| e.to_string())?;
    Ok(out)
}

fn band_rows(width: u32, height: u32, threads: usize) -> u32 {
    let mcus_across = width.div_ceil(MCU_ROWS).max(1);
    let most = (MOST_RESTART_MCUS / mcus_across).max(1) * MCU_ROWS;
    let even = height.div_ceil(threads.max(1) as u32).div_ceil(MCU_ROWS) * MCU_ROWS;
    even.max(FEWEST_BAND_ROWS).min(most)
}

fn stitched(bands: &[Encoded], height: u32, restart_mcus: u32) -> Option<Vec<u8>> {
    let first = bands.first()?;
    let sos = first.sos;
    let height = u16::try_from(height).ok()?;
    let restart = u16::try_from(restart_mcus).ok()?;
    let mut out = Vec::with_capacity(bands.iter().map(|b| b.entropy().len() + 2).sum::<usize>() + first.scan + 8);
    out.extend_from_slice(&first.bytes[..sos]);
    out[first.sof + 5..first.sof + 7].copy_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[0xFF, DRI, 0, 4]);
    out.extend_from_slice(&restart.to_be_bytes());
    out.extend_from_slice(&first.bytes[sos..first.scan]);
    for (i, band) in bands.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(&[0xFF, RST0 + ((i - 1) % 8) as u8]);
        }
        out.extend_from_slice(band.entropy());
    }
    out.extend_from_slice(&EOI);
    Some(out)
}

pub fn encode(rgba: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    let rows = band_rows(width, height, rayon::current_num_threads());
    if width == 0 || height <= rows {
        return encode_band(rgba, width, height, quality);
    }
    let stride = width as usize * 4;
    let bands: Vec<Encoded> = rgba
        .par_chunks(stride * rows as usize)
        .map(|band| encode_band(band, width, (band.len() / stride.max(1)) as u32, quality).map(Encoded::of))
        .collect::<Result<Option<Vec<_>>, String>>()?
        .ok_or("the JPEG encoder wrote an unexpected layout")?;
    let restart_mcus = rows / MCU_ROWS * width.div_ceil(MCU_ROWS);
    match stitched(&bands, height, restart_mcus) {
        Some(out) => Ok(out),
        None => encode_band(rgba, width, height, quality),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32) -> Vec<u8> {
        (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| [(x * 7 + y * 3) as u8, (x ^ y) as u8, ((x * y) >> 3) as u8, 255])
            .collect()
    }

    fn decoded(bytes: &[u8]) -> image::RgbImage {
        image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg).expect("decodes").to_rgb8()
    }

    fn serial(rgba: &[u8], width: u32, height: u32, quality: u8) -> Vec<u8> {
        let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality).encode(&rgb, width, height, image::ExtendedColorType::Rgb8).expect("encodes");
        out
    }

    #[test]
    fn banded_decodes_to_the_serial_encoders_pixels() {
        for (width, height) in [(997, 613), (1024, 683), (64, 1031), (3, 900), (2048, 1365)] {
            let rgba = frame(width, height);
            let banded = encode(&rgba, width, height, 80).expect("encodes");
            let reference = serial(&rgba, width, height, 80);
            let (a, b) = (decoded(&banded), decoded(&reference));
            assert_eq!(a.dimensions(), (width, height));
            assert!(a.as_raw() == b.as_raw(), "{width}x{height} decodes differently");
        }
    }

    #[test]
    fn a_frame_shorter_than_a_band_is_one_plain_jpeg() {
        let rgba = frame(320, 40);
        let out = encode(&rgba, 320, 40, 80).expect("encodes");
        assert_eq!(out, serial(&rgba, 320, 40, 80));
        assert!(!out.windows(2).any(|w| w == [0xFF, DRI]));
    }

    #[test]
    fn restart_intervals_fit_their_field_on_the_widest_frames() {
        for width in [8, 2048, 65_535] {
            let rows = band_rows(width, 60_000, 8);
            assert_eq!(rows % MCU_ROWS, 0);
            assert!(rows / MCU_ROWS * width.div_ceil(MCU_ROWS) <= MOST_RESTART_MCUS);
        }
    }
}
