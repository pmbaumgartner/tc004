//! Writes temperature grids next to their photos.

use crate::files::{self, Folder};
use crate::thermal::Thermal;
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

mod tiff;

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

/// Return the grid for the summary only if we wrote a new export.
pub fn export(
    folder: &Folder,
    photo: &Path,
    jpeg: &[u8],
    options: Options,
) -> Result<Option<Thermal>> {
    if !options.tiff && !options.csv {
        return Ok(None);
    }
    let thermal = Thermal::from_jpeg(jpeg)?;
    let mut pending = Vec::new();
    for (format, path) in options.outputs(photo) {
        let name = path.file_name().context("missing file name")?;
        let bytes = match format {
            Format::Tiff => tiff::encode(photo, jpeg, &thermal)?,
            Format::Csv => to_csv(&thermal).into_bytes(),
        };
        // Both formats are deterministic. Comparing the entire file also catches
        // edited pixels and damaged metadata without parsing an unknown TIFF.
        if let Some(size) = folder.size(name)?
            && !options.force
        {
            ensure!(
                size == bytes.len() as u64 && folder.read(name)? == bytes,
                "{} differs from the current export. It may be damaged, edited or out of date. \
                 It was left alone. Use --force to replace it.",
                path.display()
            );
        } else {
            pending.push((path, bytes));
        }
    }
    // Check both destinations before publishing either one.
    if pending.is_empty() {
        return Ok(None);
    }
    for (path, bytes) in pending {
        let name = path.file_name().context("missing file name")?;
        folder
            .write(name, &bytes, None, options.force)
            .with_context(|| format!("could not write {}", path.display()))?;
    }
    Ok(Some(thermal))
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
mod tests;
