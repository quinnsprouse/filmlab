use std::path::Path;

use lightcraft_raw::{CfaFrame, Method, Rect, Rgb32f, demosaic, decode};

fn ricoh() -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/.cache/ricoh-gr3.dng");
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e} (run scripts/fixtures.sh)", path.display()))
}

fn bits(img: &Rgb32f, r: Rect) -> Vec<u32> {
    (r.y..r.y + r.height).flat_map(|y| img.data[y * img.width + r.x..][..r.width].iter().flat_map(|p| p.map(f32::to_bits))).collect()
}

#[test]
fn developing_from_the_integer_mosaic_matches_the_normalised_path_and_any_region_matches_the_whole_frame() {
    let raw = decode(&ricoh()).expect("the fixture decodes");
    let whole = raw.develop(Method::Ahd).expect("the fixture develops");
    let two_step = raw.finish_demosaiced(demosaic(&raw.normalized().expect("the fixture normalises"), Method::Ahd));
    let everything = Rect::new(0, 0, whole.width, whole.height);
    assert_eq!(bits(&whole, everything), bits(&two_step, everything));

    let frame = CfaFrame::new(raw).unwrap_or_else(|_| panic!("a Ricoh DNG develops region by region"));
    let (w, h) = frame.developed_size();
    assert_eq!((w, h), (whole.width, whole.height));
    let regions = [
        Rect::new(0, 0, 1600, 1000),
        Rect::new((w - 1600) / 2, (h - 1000) / 2, 1600, 1000),
        Rect::new(w - 1601, h - 999, 1601, 999),
        Rect::new(127, 129, 131, 3),
        Rect::new(w - 5, 0, 5, h),
    ];
    for r in regions {
        let region = frame.demosaic_region(r);
        assert_eq!((region.width, region.height), (r.width, r.height));
        assert_eq!(bits(&region, Rect::new(0, 0, r.width, r.height)), bits(&whole, r), "{r:?}");
    }
}
