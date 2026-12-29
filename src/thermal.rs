//! Reads the temperature grid that the TC004 Mini hides after the end of each JPEG.
//!
//! The grid sits at the very end of the file:
//!
//! | Bytes | Meaning                                         |
//! |-------|-------------------------------------------------|
//! | 4     | Marker `FF EE 55 01`                            |
//! | 4     | Length of everything after this field           |
//! | 2 + 2 | Width and height (128 x 128)                    |
//! | 2     | Always `01 01`                                  |
//! | rest  | One little-endian `u16` per reading, kelvin * 64 |
//!
//! The header numbers are big-endian.
//!
//! The camera makes two mistakes, worked out from 35 real photos:
//!
//! - The readings start one place late. The `01 01` sits where the top left
//!   reading should be, and there is one surplus reading at the end.
//! - Most files have a block of misplaced bytes. See [`undo_misplaced_block`].

use std::fmt;

const MARKER: [u8; 4] = [0xFF, 0xEE, 0x55, 0x01];
/// Marker and length field.
const PREAMBLE: usize = 8;
/// Width, height and the unknown field. The length field counts these.
const DIMENSIONS: usize = 6;

const SECTOR: usize = 512;
/// The camera writes the end of the file in one transfer of this many sectors.
const TRANSFER: usize = 63 * SECTOR;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    NotJpeg,
    NoGrid,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotJpeg => "not a JPEG file",
            Self::NoGrid => "no temperature data (was the photo edited or re-saved?)",
        })
    }
}

impl std::error::Error for Error {}

/// Temperatures in degrees Celsius, row by row, turned the same way up as the photo.
#[derive(Debug, PartialEq)]
pub struct Thermal {
    pub width: usize,
    pub height: usize,
    pub celsius: Vec<f32>,
    /// Zero-based (x, y) in the oriented grid, measured from the top left.
    pub estimated: Vec<(usize, usize)>,
    /// Signed displacement applied to the misplaced block. Zero means no repair.
    pub block_shift_bytes: i8,
    /// Clockwise rotation applied to the sensor grid.
    pub rotation_degrees: u16,
}

impl Thermal {
    pub fn from_jpeg(file: &[u8]) -> Result<Self, Error> {
        if !file.starts_with(&[0xFF, 0xD8]) {
            return Err(Error::NotJpeg);
        }
        let grid = find_grid(file).ok_or(Error::NoGrid)?;
        let (stored, repair) = undo_misplaced_block(file, &grid);

        // Move every reading along by one. The first is missing, and the last is surplus.
        let mut lost = vec![0];
        if let Some(block) = &repair
            && block.lost + 1 < stored.len()
        {
            lost.push(block.lost + 1);
        }
        let mut celsius = vec![0.0; stored.len()];
        for (reading, &raw) in celsius[1..].iter_mut().zip(&stored) {
            *reading = to_celsius(raw);
        }
        for &i in &lost {
            celsius[i] = estimate(&celsius, grid.width, i, &lost);
        }
        let sensor = Self {
            width: grid.width,
            height: grid.height,
            celsius,
            estimated: lost
                .into_iter()
                .map(|i| (i % grid.width, i / grid.width))
                .collect(),
            block_shift_bytes: repair.map_or(0, |block| block.shift),
            rotation_degrees: 0,
        };
        Ok(sensor.oriented(exif_orientation(file)))
    }

    pub fn at(&self, x: usize, y: usize) -> f32 {
        self.celsius[y * self.width + x]
    }

    /// Average of the four readings around the middle, like the camera's crosshair.
    pub fn center(&self) -> f32 {
        let (x, y) = (self.width / 2, self.height / 2);
        (self.at(x - 1, y - 1) + self.at(x, y - 1) + self.at(x - 1, y) + self.at(x, y)) / 4.0
    }

    pub fn range(&self) -> [f32; 2] {
        self.celsius
            .iter()
            .fold([f32::INFINITY, f32::NEG_INFINITY], |[min, max], &t| {
                [min.min(t), max.max(t)]
            })
    }

    /// Use the same mapping for the readings and the locations of estimates.
    fn oriented(self, orientation: u8) -> Self {
        let (w, h) = (self.width, self.height);
        match orientation {
            3 => self.rotate(w, h, 180, |(x, y)| (w - 1 - x, h - 1 - y)),
            6 => self.rotate(h, w, 90, |(x, y)| (h - 1 - y, x)),
            8 => self.rotate(h, w, 270, |(x, y)| (y, w - 1 - x)),
            _ => self,
        }
    }

    fn rotate(
        self,
        width: usize,
        height: usize,
        rotation_degrees: u16,
        rotate: impl Fn((usize, usize)) -> (usize, usize),
    ) -> Self {
        let mut celsius = vec![0.0; width * height];
        for y in 0..self.height {
            for x in 0..self.width {
                let (column, row) = rotate((x, y));
                celsius[row * width + column] = self.at(x, y);
            }
        }
        Self {
            width,
            height,
            celsius,
            estimated: self.estimated.into_iter().map(rotate).collect(),
            rotation_degrees,
            ..self
        }
    }
}

fn to_celsius(raw: u16) -> f32 {
    (f64::from(raw) / 64.0 - 273.15) as f32
}

struct Grid {
    /// Offset of the marker.
    start: usize,
    /// Offset of the first reading.
    data: usize,
    width: usize,
    height: usize,
}

fn find_grid(file: &[u8]) -> Option<Grid> {
    let latest = file.len().checked_sub(PREAMBLE + DIMENSIONS)?;
    (0..=latest).rev().find_map(|start| {
        let header = &file[start..start + PREAMBLE + DIMENSIONS];
        if header[..4] != MARKER {
            return None;
        }
        let length = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
        let width = usize::from(u16::from_be_bytes([header[8], header[9]]));
        let height = usize::from(u16::from_be_bytes([header[10], header[11]]));
        let fits = file.len() - start - PREAMBLE == length
            && length - DIMENSIONS == width * height * 2
            && width >= 2
            && height >= 2;
        fits.then_some(Grid {
            start,
            data: start + PREAMBLE + DIMENSIONS,
            width,
            height,
        })
    })
}

struct BlockRepair {
    shift: i8,
    /// Index of the missing reading before correcting the one-reading delay.
    lost: usize,
}

/// Undo a file-writing bug in the camera and report the actual repair.
///
/// The camera writes the last 63 whole sectors in one go. Unless the grid starts
/// at a multiple of 4 bytes, that block lands 1 or 2 bytes away from where it
/// belongs, and the byte or two at one end is lost. An odd distance swaps the high
/// and low bytes, which turns the temperatures into nonsense.
fn undo_misplaced_block(file: &[u8], grid: &Grid) -> (Vec<u16>, Option<BlockRepair>) {
    let original = || (readings(&file[grid.data..]), None);

    let end = file.len() / SECTOR * SECTOR;
    let Some(start) = end.checked_sub(TRANSFER) else {
        return original();
    };
    // Where the block belongs, and the bytes that were lost.
    let (shift, lost) = match grid.start.wrapping_neg() % 4 {
        1 => (-1_i8, end - 1),
        2 => (-2, end - 2),
        3 => (1, start),
        _ => return original(),
    };

    let target = start.checked_add_signed(isize::from(shift));
    let Some(target) = target.filter(|&at| at >= grid.data && lost >= grid.data) else {
        return original();
    };

    let mut fixed = file[grid.data..].to_vec();
    let length = TRANSFER.min(file.len() - target);
    let offset = target - grid.data;
    fixed[offset..offset + length].copy_from_slice(&file[start..start + length]);
    let fixed = readings(&fixed);

    // An odd distance is unmistakable, so make sure that the repair really helped.
    // Moving a block by 2 bytes only shifts the picture by one reading, which
    // is too subtle to check.
    if shift.abs() == 1 {
        let original = readings(&file[grid.data..]);
        if roughness(&original) <= roughness(&fixed) {
            return (original, None);
        }
    }
    (
        fixed,
        Some(BlockRepair {
            shift,
            lost: (lost - grid.data) / 2,
        }),
    )
}

fn readings(bytes: &[u8]) -> Vec<u16> {
    let (pairs, _) = bytes.as_chunks::<2>();
    pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect()
}

/// Total difference between neighboring readings. Real scenes score low.
fn roughness(raw: &[u16]) -> u64 {
    raw.windows(2).map(|p| u64::from(p[0].abs_diff(p[1]))).sum()
}

/// Average of the good readings directly above, below, left and right.
fn estimate(celsius: &[f32], width: usize, i: usize, lost: &[usize]) -> f32 {
    let x = i % width;
    let neighbors = [
        (x > 0).then(|| i - 1),
        (x + 1 < width).then_some(i + 1),
        i.checked_sub(width),
        Some(i + width).filter(|&n| n < celsius.len()),
    ];
    let good: Vec<f32> = neighbors
        .into_iter()
        .flatten()
        .filter(|n| !lost.contains(n))
        .map(|n| celsius[n])
        .collect();
    good.iter().sum::<f32>() / good.len() as f32
}

/// The orientation tag from the photo's EXIF block, or 1 (upright) if it has none.
fn exif_orientation(file: &[u8]) -> u8 {
    read_orientation(file).unwrap_or(1)
}

fn read_orientation(file: &[u8]) -> Option<u8> {
    let mut at = 2;
    loop {
        let segment = file.get(at..at + 4)?;
        let length = usize::from(u16::from_be_bytes([segment[2], segment[3]]));
        // Stop where the picture data starts.
        if segment[0] != 0xFF || segment[1] == 0xDA {
            return None;
        }
        let body = file.get(at + 4..at + 2 + length)?;
        if segment[1] == 0xE1
            && let Some(tiff) = body.strip_prefix(b"Exif\0\0")
        {
            return orientation_tag(tiff);
        }
        at += 2 + length;
    }
}

fn orientation_tag(tiff: &[u8]) -> Option<u8> {
    let big = match tiff.get(..2)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let b = tiff.get(at..at + 2)?.try_into().ok()?;
        Some(if big {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    };
    let b = tiff.get(4..8)?.try_into().ok()?;
    let ifd = if big {
        u32::from_be_bytes(b)
    } else {
        u32::from_le_bytes(b)
    } as usize;
    (0..usize::from(u16_at(ifd)?))
        .map(|i| ifd + 2 + 12 * i)
        .find(|&entry| u16_at(entry) == Some(0x0112))
        .and_then(|entry| u16_at(entry + 8))
        .and_then(|value| u8::try_from(value).ok())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const SIDE: usize = 128;

    /// A smooth scene, about 20 to 36 degrees C, where neighbors always differ.
    fn scene() -> Vec<u16> {
        (0..SIDE * SIDE)
            .map(|i| 18762 + (i % SIDE) as u16 * 3 + (i / SIDE) as u16 * 5)
            .collect()
    }

    /// Build an undamaged photo whose grid header starts at `start`.
    pub fn photo(start: usize, raw: &[u16], orientation: u8) -> Vec<u8> {
        let mut file = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, 34];
        file.extend(b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0");
        file.extend([orientation, 0, 0, 0, 0, 0, 0]);
        file.extend([0xFF, 0xDA]);
        file.resize(start - 2, 0x55);
        file.extend([0xFF, 0xD9]);
        file.extend(MARKER);
        file.extend(((raw.len() * 2 + DIMENSIONS) as u32).to_be_bytes());
        file.extend((SIDE as u16).to_be_bytes());
        file.extend(((raw.len() / SIDE) as u16).to_be_bytes());
        file.extend([1, 1]);
        // The first reading is missing, and the last one is surplus.
        file.extend(raw[1..].iter().flat_map(|v| v.to_le_bytes()));
        file.extend([0x12, 0x49]);
        file
    }

    /// Misplace a block the way the camera does.
    fn damage(file: &mut [u8], start: usize) {
        let end = file.len() / SECTOR * SECTOR;
        let block = end - TRANSFER;
        let source = match start.wrapping_neg() % 4 {
            1 => block - 1,
            2 => block - 2,
            3 => block + 1,
            _ => block,
        };
        file.copy_within(source..source + TRANSFER, block);
    }

    /// Every reading must be exact, apart from the estimated ones.
    fn assert_matches(actual: &Thermal, raw: &[u16], estimated: usize) {
        assert_eq!(actual.estimated.len(), estimated);
        assert_eq!(actual.celsius.len(), raw.len());
        for (i, (&a, &r)) in actual.celsius.iter().zip(raw).enumerate() {
            let e = to_celsius(r);
            assert!((a - e).abs() < 0.2, "reading {i}: {a} is not {e}");
            if !actual
                .estimated
                .contains(&(i % actual.width, i / actual.width))
            {
                assert_eq!(a, e, "reading {i} should be exact");
            }
        }
    }

    #[test]
    fn skips_a_repair_that_would_start_before_the_file() {
        let raw = &scene()[..SIDE * 126];
        for start in [66, 67] {
            let file = photo(start, raw, 1);
            assert_eq!(file.len() / SECTOR * SECTOR, TRANSFER);
            assert_matches(&Thermal::from_jpeg(&file).unwrap(), raw, 1);
        }
    }

    #[test]
    fn repairs_every_alignment() {
        for start in 58_880..58_880 + SECTOR {
            let mut file = photo(start, &scene(), 1);
            damage(&mut file, start);
            let thermal = Thermal::from_jpeg(&file).unwrap();
            // Near the end of a sector, the lost reading is the surplus one.
            let nothing_lost = start.is_multiple_of(4) || file.len() % SECTOR < 2;
            assert_matches(&thermal, &scene(), if nothing_lost { 1 } else { 2 });
            assert_eq!(thermal.block_shift_bytes, [0, 1, -2, -1][start % 4]);
        }
    }

    #[test]
    fn leaves_oddly_placed_undamaged_files_alone() {
        for start in (58_881..58_880 + SECTOR).step_by(2) {
            let thermal = Thermal::from_jpeg(&photo(start, &scene(), 1)).unwrap();
            assert_matches(&thermal, &scene(), 1);
            assert_eq!(thermal.block_shift_bytes, 0);
        }
    }

    #[test]
    fn reports_both_estimates_in_output_coordinates() {
        // At this alignment the damaged block loses the reading at (121, 1).
        let start = 58_881;
        for (orientation, degrees, first, second) in [
            (1, 0, (0, 0), (121, 1)),
            (3, 180, (127, 127), (6, 126)),
            (6, 90, (127, 0), (126, 121)),
            (8, 270, (0, 127), (1, 6)),
        ] {
            let mut file = photo(start, &scene(), orientation);
            damage(&mut file, start);
            let grid = Thermal::from_jpeg(&file).unwrap();
            assert_eq!(grid.rotation_degrees, degrees);
            assert_eq!(grid.estimated.len(), 2);
            assert!(grid.estimated.contains(&first));
            assert!(grid.estimated.contains(&second));
            assert_eq!(grid.block_shift_bytes, 1);
        }
    }

    #[test]
    fn rotates_estimates_on_a_rectangular_grid() {
        let mut raw = [18_500; SIDE * 2];
        raw[SIDE] = 0x4914; // The bottom left becomes the top left.
        let grid = Thermal::from_jpeg(&photo(100, &raw, 6)).unwrap();
        assert_eq!((grid.width, grid.height), (2, SIDE));
        assert_eq!(grid.estimated, [(1, 0)]);
        assert!((grid.at(0, 0) - 19.1625).abs() < 1e-4);
    }

    #[test]
    fn turns_the_grid_like_the_photo() {
        let raw = scene();
        let upright = Thermal::from_jpeg(&photo(58_880, &raw, 1)).unwrap();
        let end = SIDE - 1;
        // Which stored corner should appear at the top left and top right.
        for (orientation, left, right) in [
            (3, (end, end), (0, end)),
            (6, (0, end), (0, 0)),
            (8, (end, 0), (end, end)),
        ] {
            let thermal = Thermal::from_jpeg(&photo(58_880, &raw, orientation)).unwrap();
            assert_eq!(
                thermal.at(0, 0),
                upright.at(left.0, left.1),
                "{orientation}"
            );
            assert_eq!(
                thermal.at(end, 0),
                upright.at(right.0, right.1),
                "{orientation}"
            );
        }
    }

    #[test]
    fn rejects_files_without_a_grid() {
        assert_eq!(Thermal::from_jpeg(b""), Err(Error::NotJpeg));
        assert_eq!(Thermal::from_jpeg(b"hello"), Err(Error::NotJpeg));
        assert_eq!(Thermal::from_jpeg(&[0xFF, 0xD8]), Err(Error::NoGrid));
        let mut cut_short = photo(58_880, &scene(), 8);
        cut_short.pop();
        assert_eq!(Thermal::from_jpeg(&cut_short), Err(Error::NoGrid));
    }

    #[test]
    fn survives_nonsense_headers() {
        let mut file = vec![0xFF, 0xD8];
        file.extend(MARKER);
        file.extend([0; 10]);
        assert_eq!(Thermal::from_jpeg(&file), Err(Error::NoGrid));
    }
}
