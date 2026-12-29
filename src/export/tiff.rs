//! A visible heatmap with the exact Celsius grid in its first SubIFD.

use crate::thermal::Thermal;
use anyhow::{Context, Result};
use jiff::civil::DateTime;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::{Cursor, Seek, Write};
use std::path::Path;
use tiff::encoder::{
    DirectoryEncoder, Ifd, Rational, TiffEncoder, TiffKindStandard, colortype::RGB8,
};
use tiff::tags::{CompressionMethod, PhotometricInterpretation, ResolutionUnit, SampleFormat, Tag};

const DATE_TIME_ORIGINAL: Tag = Tag::Unknown(0x9003);

// Eleven equally spaced samples of the Inferno palette, from cold to hot.
const INFERNO: [[u8; 3]; 11] = [
    [0, 0, 4],
    [22, 11, 57],
    [66, 10, 104],
    [106, 23, 110],
    [147, 38, 103],
    [188, 55, 84],
    [221, 81, 58],
    [243, 120, 25],
    [252, 165, 10],
    [246, 215, 70],
    [252, 255, 164],
];

pub(super) fn encode(photo: &Path, jpeg: &[u8], thermal: &Thermal) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut out)?;
    let range = [thermal.min(), thermal.max()];
    let metadata = description(photo, jpeg, thermal, range)?;
    let grid = write_grid(&mut encoder, thermal, &metadata)?;

    // The camera records local time in the filename, with no time zone.
    let exif = if let Some(time) = taken_at(photo) {
        let mut dir = encoder.extra_directory()?;
        ascii(&mut dir, DATE_TIME_ORIGINAL, &time)?;
        Some((time, dir.finish_with_offsets()?.offset))
    } else {
        None
    };

    let height = u32::try_from(thermal.height)?;
    let mut image = encoder.new_image::<RGB8>(thermal.width.try_into()?, height)?;
    image.rows_per_strip(height)?;
    let tags = image.encoder();
    tags.write_tag(Tag::SubIfd, grid)?;
    ascii(tags, Tag::Make, "TOPDON")?;
    ascii(tags, Tag::Model, "TC004 Mini")?;
    ascii(
        tags,
        Tag::Software,
        concat!("tc004 ", env!("CARGO_PKG_VERSION")),
    )?;
    if let Some((time, offset)) = exif {
        ascii(tags, Tag::DateTime, &time)?;
        tags.write_tag(Tag::ExifDirectory, offset)?;
    }
    let caption = format!(
        "Thermal image from {:.2} to {:.2} degrees Celsius. Per-pixel temperatures are in the first SubIFD.",
        range[0], range[1]
    );
    ascii(tags, Tag::ImageDescription, &caption)?;

    let rgb: Vec<u8> = thermal
        .celsius
        .iter()
        .flat_map(|&t| color(t, range))
        .collect();
    image.write_strip(&rgb)?;
    // The next out-of-line tag must start on a word boundary, even for odd-sized images.
    if rgb.len() % 2 == 1 {
        image.encoder().write_data(0_u8)?;
    }
    image.finish()?;
    Ok(out.into_inner())
}

/// A single uncompressed strip. The high-level image encoder would add a
/// second visible page, so write this directory outside the main page chain.
fn write_grid(
    encoder: &mut TiffEncoder<impl Write + Seek>,
    thermal: &Thermal,
    metadata: &str,
) -> Result<Ifd> {
    let mut grid = encoder.extra_directory()?;
    let samples = thermal.celsius.as_slice();
    let offset = u32::try_from(grid.write_data(samples)?)?;
    let height = u32::try_from(thermal.height)?;
    grid.write_tag(Tag::ImageWidth, u32::try_from(thermal.width)?)?;
    grid.write_tag(Tag::ImageLength, height)?;
    grid.write_tag(Tag::SamplesPerPixel, 1_u16)?;
    grid.write_tag(Tag::BitsPerSample, 32_u16)?;
    grid.write_tag(Tag::SampleFormat, SampleFormat::IEEEFP.to_u16())?;
    grid.write_tag(Tag::Compression, CompressionMethod::None.to_u16())?;
    grid.write_tag(
        Tag::PhotometricInterpretation,
        PhotometricInterpretation::BlackIsZero.to_u16(),
    )?;
    grid.write_tag(Tag::RowsPerStrip, height)?;
    grid.write_tag(Tag::StripOffsets, offset)?;
    grid.write_tag(Tag::StripByteCounts, u32::try_from(size_of_val(samples))?)?;
    grid.write_tag(Tag::XResolution, Rational { n: 1, d: 1 })?;
    grid.write_tag(Tag::YResolution, Rational { n: 1, d: 1 })?;
    grid.write_tag(Tag::ResolutionUnit, ResolutionUnit::None)?;
    ascii(&mut grid, Tag::ImageDescription, metadata)?;
    Ok(Ifd(grid.finish_with_offsets()?.offset))
}

fn ascii(
    dir: &mut DirectoryEncoder<'_, impl Write + Seek, TiffKindStandard>,
    tag: Tag,
    value: &str,
) -> Result<()> {
    dir.write_tag(tag, value)?;
    // Strings over four bytes live outside the directory. The encoder adds
    // the NUL terminator but omits the following alignment byte.
    let length = value.len() + 1;
    if length > 4 && length % 2 == 1 {
        dir.write_data(0_u8)?;
    }
    Ok(())
}

fn color(celsius: f32, [min, max]: [f32; 2]) -> [u8; 3] {
    if min == max {
        return INFERNO[INFERNO.len() / 2];
    }
    let last = INFERNO.len() - 1;
    let position = (celsius - min) / (max - min) * last as f32;
    let i = (position as usize).min(last - 1);
    let fraction = position - i as f32;
    std::array::from_fn(|channel| {
        let a = f32::from(INFERNO[i][channel]);
        let b = f32::from(INFERNO[i + 1][channel]);
        (a + (b - a) * fraction).round() as u8
    })
}

fn taken_at(photo: &Path) -> Option<String> {
    const FORMAT: &str = "%Y%m%d%H%M%S";
    let digits = photo.file_stem()?.to_str()?.strip_prefix("IR")?;
    if digits.len() != 14 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let date = DateTime::strptime(FORMAT, digits).ok()?;
    // Jiff maps second 60 to 59. Only record an exact match.
    if date.strftime(FORMAT).to_string() != digits {
        return None;
    }
    Some(date.strftime("%Y:%m:%d %H:%M:%S").to_string())
}

/// Versioned JSON in ImageDescription. The checksum covers the original JPEG,
/// including the appended grid, before any repairs or rotation.
fn description(photo: &Path, jpeg: &[u8], thermal: &Thermal, range: [f32; 2]) -> Result<String> {
    let name = photo.file_name().context("missing file name")?;
    let metadata = json!({
        "schema_version": 2,
        "decoder": "tc004",
        "decoder_version": env!("CARGO_PKG_VERSION"),
        "source_filename": name.to_string_lossy(),
        "source_sha256": format!("{:x}", Sha256::digest(jpeg)),
        "temperature_unit": "Celsius",
        "preview": {
            "palette": "inferno",
            "rgb_stops": INFERNO,
            "range_celsius": range,
        },
        "emissivity": null,
        "rotation_degrees_clockwise": thermal.rotation_degrees,
        "estimated_pixels": thermal.estimated,
        "coordinates": {"order": "xy", "origin": "top-left", "base": 0},
        "repair": {
            "reading_shift": 1,
            "block_shift_bytes": thermal.block_shift_bytes,
            "estimation": "mean_of_valid_orthogonal_neighbors"
        }
    });

    // TIFF ASCII cannot contain UTF-8. Escaping UTF-16 units also handles
    // filenames containing characters represented by surrogate pairs.
    let json = metadata.to_string();
    let mut ascii = String::with_capacity(json.len());
    for unit in json.encode_utf16() {
        if unit < 128 {
            ascii.push(unit as u8 as char);
        } else {
            write!(ascii, "\\u{unit:04x}")?;
        }
    }
    Ok(ascii)
}
