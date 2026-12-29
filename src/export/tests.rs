use super::*;
use crate::thermal::tests::photo;
use ::tiff::decoder::{Decoder, DecodingResult};
use ::tiff::tags::Tag;
use serde_json::json;
use std::fs;
use std::io::Cursor;

const TIFF: Options = Options {
    tiff: true,
    csv: false,
    force: false,
};

fn sample() -> Thermal {
    Thermal {
        width: 3,
        height: 2,
        celsius: vec![-1.5, 0.0, 20.25, 21.0, 22.0, 100.125],
        estimated: vec![(2, 1)],
        block_shift_bytes: -2,
        rotation_degrees: 180,
    }
}

fn encode(name: &str, thermal: &Thermal) -> Vec<u8> {
    tiff::encode(Path::new(name), b"abc", thermal, thermal.range()).unwrap()
}

// The decoder exposes SubIFD tags but only decodes pixels from main pages.
// Point the header of a test copy at the grid to decode the full image.
fn grid_decoder(mut bytes: Vec<u8>) -> Decoder<Cursor<Vec<u8>>> {
    let mut main = Decoder::new(Cursor::new(&bytes)).unwrap();
    let offset = main.get_tag_u32(Tag::SubIfd).unwrap();
    bytes[4..8].copy_from_slice(&offset.to_ne_bytes());
    Decoder::new(Cursor::new(bytes)).unwrap()
}

fn date_time_original(decoder: &mut Decoder<Cursor<Vec<u8>>>) -> Option<String> {
    let exif = decoder.find_tag(Tag::ExifDirectory).unwrap()?;
    let dir = decoder
        .read_directory(exif.into_ifd_pointer().unwrap())
        .unwrap();
    decoder
        .read_directory_tags(&dir)
        .find_tag(Tag::Unknown(0x9003))
        .unwrap()
        .map(|value| value.into_string().unwrap())
}

#[test]
fn tiff_shows_one_color_image_with_a_caption_and_standard_tags() {
    let bytes = encode("private/IR20261229111017.jpeg", &sample());
    let mut decoder = Decoder::new(Cursor::new(bytes)).unwrap();
    assert_eq!(decoder.dimensions().unwrap(), (3, 2));
    assert!(!decoder.more_images());
    assert_eq!(decoder.colortype().unwrap(), ::tiff::ColorType::RGB(8));
    let caption = decoder.get_tag_ascii_string(Tag::ImageDescription).unwrap();
    assert!(caption.contains("Celsius"), "{caption}");
    let temperatures = caption
        .split(|c: char| !c.is_ascii_digit() && !matches!(c, '-' | '.'))
        .filter_map(|s| s.parse::<f32>().ok());
    for endpoint in [-1.5, 100.125] {
        assert!(
            temperatures
                .clone()
                .any(|value| (value - endpoint).abs() < 0.01),
            "missing {endpoint} in {caption}"
        );
    }
    assert_eq!(decoder.get_tag_ascii_string(Tag::Make).unwrap(), "TOPDON");
    assert_eq!(
        decoder.get_tag_ascii_string(Tag::Model).unwrap(),
        "TC004 Mini"
    );
    assert_eq!(
        decoder.get_tag_ascii_string(Tag::Software).unwrap(),
        concat!("tc004 ", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        decoder.get_tag_ascii_string(Tag::DateTime).unwrap(),
        "2026:12:29 11:10:17"
    );
    assert_eq!(
        date_time_original(&mut decoder).as_deref(),
        Some("2026:12:29 11:10:17")
    );
    let DecodingResult::U8(rgb) = decoder.read_image().unwrap() else {
        panic!("expected RGB bytes");
    };
    assert_eq!(&rgb[..3], &[0, 0, 4]);
    assert_eq!(&rgb[15..], &[252, 255, 164]);
}

#[test]
fn subifd_keeps_exact_values_and_records_the_source_and_repairs() {
    let bytes = encode("private/IR20261229111017.jpeg", &sample());
    let mut decoder = grid_decoder(bytes);
    assert_eq!(decoder.dimensions().unwrap(), (3, 2));
    assert!(!decoder.more_images());
    let description = decoder.get_tag_ascii_string(Tag::ImageDescription).unwrap();
    let info: serde_json::Value = serde_json::from_str(&description).unwrap();
    assert_eq!(info["schema_version"], 2);
    assert_eq!(info["preview"]["palette"], "inferno");
    assert_eq!(info["preview"]["range_celsius"], json!([-1.5, 100.125]));
    assert_eq!(info["preview"]["rgb_stops"][5], json!([188, 55, 84]));
    assert_eq!(info["decoder"], "tc004");
    assert_eq!(info["decoder_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(info["source_filename"], "IR20261229111017.jpeg");
    assert_eq!(
        info["source_sha256"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(info["temperature_unit"], "Celsius");
    assert!(info.get("emissivity").unwrap().is_null());
    assert_eq!(info["estimated_pixels"], json!([[2, 1]]));
    assert_eq!(
        info["coordinates"],
        json!({"order":"xy", "origin":"top-left", "base":0})
    );
    assert_eq!(info["rotation_degrees_clockwise"], 180);
    assert_eq!(info["repair"]["block_shift_bytes"], -2);
    assert_eq!(info["repair"]["reading_shift"], 1);
    assert_eq!(
        info["repair"]["estimation"],
        "mean_of_valid_orthogonal_neighbors"
    );
    let DecodingResult::F32(values) = decoder.read_image().unwrap() else {
        panic!("not 32-bit float");
    };
    assert_eq!(values, sample().celsius);
}

#[test]
fn tiff_preserves_unicode_filenames_in_ascii_json() {
    let name = "café \"🌡\".jpeg";
    let bytes = encode(name, &sample());
    let mut decoder = grid_decoder(bytes);
    let text = decoder.get_tag_ascii_string(Tag::ImageDescription).unwrap();
    assert!(text.is_ascii());
    let info: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(info["source_filename"], name);
}

#[test]
fn omits_capture_time_for_unknown_or_invalid_dates() {
    for name in [
        "holiday.jpeg",
        "IR2026.jpeg",
        "IR20260229113713.jpeg",
        "IR20261229250101.jpeg",
        "IR20261229111060.jpeg",
    ] {
        let bytes = encode(name, &sample());
        let mut decoder = Decoder::new(Cursor::new(bytes)).unwrap();
        assert!(decoder.find_tag(Tag::DateTime).unwrap().is_none(), "{name}");
        assert_eq!(date_time_original(&mut decoder), None, "{name}");
    }
}

#[test]
fn flat_scene_uses_the_middle_color_and_preserves_negative_temperatures() {
    let mut scene = sample();
    scene.celsius.fill(-12.5);
    let bytes = encode("flat.jpg", &scene);
    let mut main = Decoder::new(Cursor::new(&bytes)).unwrap();
    let DecodingResult::U8(rgb) = main.read_image().unwrap() else {
        panic!()
    };
    assert_eq!(rgb, [188, 55, 84].repeat(6));
    let mut grid = grid_decoder(bytes);
    let DecodingResult::F32(data) = grid.read_image().unwrap() else {
        panic!()
    };
    assert_eq!(data, scene.celsius);
}

#[test]
fn aligns_the_directory_and_all_external_values() {
    // Check the file layout directly. A tolerant decoder accepts odd offsets.
    for name in ["a.jpg", "ab.jpg", "IR20261229111017.jpeg"] {
        let mut scene = sample();
        scene.height = 3;
        scene.celsius.extend([0.0, 0.5, 1.0]);
        let bytes = encode(name, &scene);
        let u16_at = |i| u16::from_ne_bytes(bytes[i..i + 2].try_into().unwrap());
        let u32_at = |i| u32::from_ne_bytes(bytes[i..i + 4].try_into().unwrap());
        let mut directories = vec![u32_at(4) as usize];
        while let Some(directory) = directories.pop() {
            assert_eq!(directory % 2, 0);
            for i in 0..usize::from(u16_at(directory)) {
                let entry = directory + 2 + i * 12;
                let tag = u16_at(entry);
                let width = match u16_at(entry + 2) {
                    2 => 1,      // ASCII
                    3 => 2,      // SHORT
                    4 | 13 => 4, // LONG or IFD
                    5 => 8,      // RATIONAL
                    other => panic!("unexpected tag type {other}"),
                };
                if width * u32_at(entry + 4) > 4 || tag == Tag::StripOffsets.to_u16() {
                    assert_eq!(u32_at(entry + 8) % 2, 0, "tag {tag} in {name}");
                }
                if tag == Tag::ExifDirectory.to_u16() || tag == Tag::SubIfd.to_u16() {
                    directories.push(u32_at(entry + 8) as usize);
                }
            }
        }
    }
}

fn export_folder() -> (tempfile::TempDir, Folder, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let folder = Folder::open(dir.path()).unwrap();
    let path = dir.path().join("a.jpeg");
    (dir, folder, path)
}

#[test]
fn verifies_existing_tiffs_and_only_replaces_them_on_request() {
    let (_dir, folder, path) = export_folder();
    let tiff = path.with_extension("tiff");
    let mut jpeg = photo(100, &[18_500; 256], 1);
    let save = |jpeg: &[u8], force| export(&folder, &path, jpeg, Options { force, ..TIFF });
    assert!(save(&jpeg, false).unwrap().is_some());
    let good = fs::read(&tiff).unwrap();
    assert!(save(&jpeg, false).unwrap().is_none());

    let mut edited = good.clone();
    let mut reader = Decoder::new(Cursor::new(&good)).unwrap();
    let pixels = reader.get_tag_u32(Tag::StripOffsets).unwrap();
    edited[pixels as usize] ^= 1;
    let mut altered_grid = good.clone();
    let samples = grid_decoder(good.clone())
        .get_tag_u32(Tag::StripOffsets)
        .unwrap();
    altered_grid[samples as usize] ^= 1;
    for broken in [vec![], good[..20].to_vec(), edited, altered_grid] {
        fs::write(&tiff, &broken).unwrap();
        let error = save(&jpeg, false).unwrap_err().to_string();
        assert!(error.contains("a.tiff") && error.contains("--force"));
        assert_eq!(fs::read(&tiff).unwrap(), broken);
        assert!(save(&jpeg, true).unwrap().is_some());
        assert_eq!(fs::read(&tiff).unwrap(), good);
    }

    // Editing the JPEG outside the temperature grid still invalidates the export.
    jpeg[80] ^= 1;
    assert!(save(&jpeg, false).is_err());
    assert_eq!(fs::read(&tiff).unwrap(), good);
    save(&jpeg, true).unwrap();
    assert_ne!(fs::read(&tiff).unwrap(), good);
    assert!(save(&jpeg, false).unwrap().is_none());
}

#[test]
fn stale_csv_prevents_a_partial_export() {
    let (_dir, folder, path) = export_folder();
    let csv = path.with_extension("csv");
    let jpeg = photo(100, &[18_500; 256], 1);
    let options = Options { csv: true, ..TIFF };
    fs::write(&csv, "older data").unwrap();
    let error = export(&folder, &path, &jpeg, options).unwrap_err();
    assert!(error.to_string().contains("a.csv"));
    assert_eq!(fs::read(&csv).unwrap(), b"older data");
    assert!(!path.with_extension("tiff").exists());
    export(
        &folder,
        &path,
        &jpeg,
        Options {
            force: true,
            ..options
        },
    )
    .unwrap();
    assert!(export(&folder, &path, &jpeg, options).unwrap().is_none());
}

#[test]
fn summarizes_only_when_at_least_one_export_is_new() {
    let (_dir, folder, path) = export_folder();
    let mut raw = [18_000; 256];
    raw[1] = 16_000;
    raw[63] = 18_256; // One center reading is 12.1°C, the other three are 8.1°C.
    raw[255] = 19_200;
    let jpeg = photo(100, &raw, 1);

    // Write the CSV first, then add a TIFF alongside the matching CSV.
    for tiff in [false, true] {
        let options = Options {
            tiff,
            csv: true,
            force: false,
        };
        let summary = export(&folder, &path, &jpeg, options).unwrap().unwrap();
        assert_eq!(
            (summary.min, summary.center, summary.max),
            (-23.15, 9.1, 26.85)
        );
        assert!(export(&folder, &path, &jpeg, options).unwrap().is_none());
    }
}

#[test]
fn csv_has_one_line_per_row() {
    assert_eq!(to_csv(&sample()), "-1.50,0.00,20.25\n21.00,22.00,100.12\n");
}
