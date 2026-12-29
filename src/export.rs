//! Writes temperature grids next to their photos.

use crate::files::{self, Folder};
use crate::thermal::Thermal;
use anyhow::{Context, Result};
use std::fmt::Write as _;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
use tiff::tags::Tag;

#[derive(Clone, Copy)]
pub struct Options {
    pub tiff: bool,
    pub csv: bool,
    pub force: bool,
}

enum Format {
    Tiff,
    Csv,
}

impl Options {
    fn outputs(self, photo: &Path) -> impl Iterator<Item = (Format, PathBuf)> {
        [
            self.tiff
                .then(|| (Format::Tiff, photo.with_extension("tiff"))),
            self.csv.then(|| (Format::Csv, photo.with_extension("csv"))),
        ]
        .into_iter()
        .flatten()
    }

    /// Protect every input, including when --force is set.
    pub fn check_paths<'a>(self, photos: impl IntoIterator<Item = &'a Path>) -> Result<()> {
        if !self.tiff && !self.csv {
            return Ok(());
        }
        files::unique(photos.into_iter().flat_map(|photo| {
            std::iter::once(photo.to_owned()).chain(self.outputs(photo).map(|(_, path)| path))
        }))
    }
}

/// Return whether anything was written.
pub fn export(folder: &Folder, photo: &Path, thermal: &Thermal, options: Options) -> Result<bool> {
    let mut written = false;
    for (format, path) in options.outputs(photo) {
        let name = path.file_name().context("missing file name")?;
        if folder.size(name)?.is_some() && !options.force {
            continue;
        }
        let bytes = match format {
            Format::Tiff => to_tiff(photo, thermal)?,
            Format::Csv => to_csv(thermal).into_bytes(),
        };
        folder
            .write(name, &bytes, None, options.force)
            .with_context(|| format!("could not write {}", path.display()))?;
        written = true;
    }
    Ok(written)
}

fn to_tiff(photo: &Path, thermal: &Thermal) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut out)?;
    let mut image =
        encoder.new_image::<Gray32Float>(thermal.width as u32, thermal.height as u32)?;
    let tags = image.encoder();
    let mut description = "Temperature in degrees Celsius. Emissivity setting unknown.".to_owned();
    if thermal.estimated > 0 {
        write!(
            description,
            " {} reading(s) lost by the camera were estimated from their neighbors.",
            thermal.estimated
        )?;
    }
    tags.write_tag(Tag::ImageDescription, description.as_str())?;
    tags.write_tag(Tag::Make, "TOPDON")?;
    tags.write_tag(Tag::Model, "TC004 Mini")?;
    tags.write_tag(Tag::Software, concat!("tc004 ", env!("CARGO_PKG_VERSION")))?;
    if let Some(taken) = taken_at(photo) {
        tags.write_tag(Tag::DateTime, taken.as_str())?;
    }
    image.write_data(&thermal.celsius)?;
    Ok(out.into_inner())
}

/// Turn `IR20261229111017.jpeg` into TIFF's `2026:12:29 11:10:17`.
fn taken_at(photo: &Path) -> Option<String> {
    let digits = photo.file_stem()?.to_str()?.strip_prefix("IR")?;
    if digits.len() != 14 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let part = |from: usize, to: usize| &digits[from..to];
    Some(format!(
        "{}:{}:{} {}:{}:{}",
        part(0, 4),
        part(4, 6),
        part(6, 8),
        part(8, 10),
        part(10, 12),
        part(12, 14)
    ))
}

fn to_csv(thermal: &Thermal) -> String {
    let mut out = String::new();
    for row in thermal.celsius.chunks(thermal.width) {
        let cells: Vec<String> = row.iter().map(|t| format!("{t:.2}")).collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiff::decoder::{Decoder, DecodingResult};

    fn sample() -> Thermal {
        Thermal {
            width: 3,
            height: 2,
            celsius: vec![-1.5, 0.0, 20.25, 21.0, 22.0, 100.125],
            estimated: 1,
        }
    }

    #[test]
    fn tiff_keeps_exact_values() {
        let bytes = to_tiff(Path::new("IR20261229111017.jpeg"), &sample()).unwrap();
        let mut decoder = Decoder::new(Cursor::new(bytes)).unwrap();
        assert_eq!(decoder.dimensions().unwrap(), (3, 2));
        assert_eq!(
            decoder.get_tag_ascii_string(Tag::DateTime).unwrap(),
            "2026:12:29 11:10:17"
        );
        let DecodingResult::F32(values) = decoder.read_image().unwrap() else {
            panic!("not 32-bit float");
        };
        assert_eq!(values, sample().celsius);
    }

    #[test]
    fn csv_has_one_line_per_row() {
        assert_eq!(to_csv(&sample()), "-1.50,0.00,20.25\n21.00,22.00,100.12\n");
    }

    #[test]
    fn ignores_other_file_names() {
        assert_eq!(taken_at(Path::new("holiday.jpeg")), None);
        assert_eq!(taken_at(Path::new("IR2026.jpeg")), None);
    }
}
