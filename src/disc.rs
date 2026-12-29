//! Lays out a virtual read-only disc without needing the contents of its files.
//!
//! The format is ISO 9660, as on a CD, with Rock Ridge extensions for full names
//! and normal permissions. Only names, sizes and dates are needed up front. File
//! contents are fetched when that part of the disc is read.

use jiff::{Timestamp, tz::Offset};
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::time::SystemTime;

const SECTOR: usize = 2048;
/// Every file starts at a multiple of this, so that a read that runs slightly past
/// one file does not fetch the next one as well.
const SPACING: u64 = 1 << 17;

pub struct File {
    /// Folder names, then the file name.
    pub path: Vec<String>,
    pub size: u64,
    pub modified: Date,
}

/// A date as ISO 9660 stores it: years since 1900, month, day, hour, minute, second,
/// and the offset from UTC in quarters of an hour.
pub type Date = [u8; 7];

/// Convert a time. This uses UTC because macOS ignores the offset field.
pub fn date(time: SystemTime) -> Date {
    let time = Timestamp::try_from(time).unwrap_or_default();
    let time = Offset::UTC.to_datetime(time);
    [
        (time.year() - 1900).clamp(0, 255) as u8,
        time.month() as u8,
        time.day() as u8,
        time.hour() as u8,
        time.minute() as u8,
        time.second() as u8,
        0,
    ]
}

pub struct Disc {
    /// Everything before the first file: volume details and folders.
    header: Vec<u8>,
    /// Where each file starts, and its size.
    files: Vec<(u64, u64)>,
    size: u64,
}

#[derive(Default)]
struct Folder {
    folders: BTreeMap<String, usize>,
    files: BTreeMap<String, usize>,
    parent: usize,
    sector: usize,
    length: usize,
}

impl Disc {
    pub fn new(label: &str, files: &[File], created: Date) -> io::Result<Self> {
        let mut folders = collect_folders(files);

        // Folder sizes do not depend on positions, so measure first and then place.
        let empty = vec![(0, 0); files.len()];
        let table_sectors = path_table(&folders, false).len().div_ceil(SECTOR);
        let mut next = 18 + 2 * table_sectors;
        for i in 0..folders.len() {
            folders[i].sector = next;
            folders[i].length = folder_records(&folders, i, files, &empty, created)?.len();
            next += folders[i].length / SECTOR;
        }

        let mut end = next as u64 * SECTOR as u64;
        let mut places = Vec::with_capacity(files.len());
        for file in files {
            let start = end.next_multiple_of(SPACING);
            places.push((start, file.size));
            end = start + file.size;
        }
        let size = end.next_multiple_of(SPACING);
        if size / SECTOR as u64 > u64::from(u32::MAX) {
            return Err(io::Error::other("too many files for one disc"));
        }

        let mut header = vec![0; next * SECTOR];
        let mut put = |sector: usize, bytes: &[u8]| {
            header[sector * SECTOR..][..bytes.len()].copy_from_slice(bytes);
        };
        let table = path_table(&folders, false);
        put(
            16,
            &volume_descriptor(
                label,
                &folders[0],
                size,
                table.len(),
                table_sectors,
                created,
            ),
        );
        put(17, b"\xFFCD001\x01");
        put(18, &table);
        put(18 + table_sectors, &path_table(&folders, true));
        for i in 0..folders.len() {
            put(
                folders[i].sector,
                &folder_records(&folders, i, files, &places, created)?,
            );
        }
        Ok(Self {
            header,
            files: places,
            size,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// The files, by index, whose contents are needed to read this part of the disc.
    pub fn files_in(&self, start: u64, length: usize) -> Range<usize> {
        let first = self.files.partition_point(|&(at, size)| at + size <= start);
        let end = self
            .files
            .partition_point(|&(at, _)| at < start + length as u64);
        first..end.max(first)
    }

    /// Append a slice of the disc using the file indices returned by `files_in`.
    pub fn append(
        &self,
        out: &mut Vec<u8>,
        start: u64,
        length: usize,
        contents: &[(usize, impl AsRef<[u8]>)],
    ) {
        let offset = out.len();
        out.resize(offset + length, 0);
        let slice = &mut out[offset..];
        overlay(slice, start, 0, &self.header);
        for (i, content) in contents {
            overlay(slice, start, self.files[*i].0, content.as_ref());
        }
    }
}

/// Copy the part of `source` (which belongs at `at`) that falls within `out` (which starts at `start`).
fn overlay(out: &mut [u8], start: u64, at: u64, source: &[u8]) {
    let from = start.max(at);
    let to = (start + out.len() as u64).min(at + source.len() as u64);
    if from < to {
        let length = (to - from) as usize;
        out[(from - start) as usize..][..length]
            .copy_from_slice(&source[(from - at) as usize..][..length]);
    }
}

/// Build the folder tree. The top folder comes first, and parents precede children.
fn collect_folders(files: &[File]) -> Vec<Folder> {
    // Sorting by depth first gives the order that the path table requires.
    let mut paths: Vec<&[String]> = files
        .iter()
        .flat_map(|f| (0..f.path.len()).map(|depth| &f.path[..depth]))
        .collect();
    paths.sort_by_key(|p| (p.len(), *p));
    paths.dedup();

    let mut folders = vec![Folder::default()];
    let mut index: BTreeMap<&[String], usize> = BTreeMap::from([(&[][..], 0)]);
    for path in paths {
        if let Some((name, parent)) = path.split_last() {
            let (parent, new) = (index[parent], folders.len());
            folders[parent].folders.insert(name.clone(), new);
            folders.push(Folder {
                parent,
                ..Default::default()
            });
            index.insert(path, new);
        }
    }
    for (i, file) in files.iter().enumerate() {
        if let Some((name, parent)) = file.path.split_last() {
            folders[index[parent]].files.insert(name.clone(), i);
        }
    }
    folders
}

fn both_u16(value: u16) -> [u8; 4] {
    let ([a, b], [c, d]) = (value.to_le_bytes(), value.to_be_bytes());
    [a, b, c, d]
}

fn both_u32(value: u32) -> [u8; 8] {
    let ([a, b, c, d], [e, f, g, h]) = (value.to_le_bytes(), value.to_be_bytes());
    [a, b, c, d, e, f, g, h]
}

/// One entry in a folder, without Rock Ridge extensions.
fn record(name: &[u8], sector: u32, length: u32, date: Date, is_folder: bool) -> Vec<u8> {
    let mut out = vec![0, 0];
    out.extend(both_u32(sector));
    out.extend(both_u32(length));
    out.extend(date);
    out.extend([if is_folder { 2 } else { 0 }, 0, 0]);
    out.extend(both_u16(1));
    out.push(name.len() as u8);
    out.extend(name);
    if out.len() % 2 == 1 {
        out.push(0);
    }
    out[0] = out.len() as u8;
    out
}

/// Add the Rock Ridge fields: permissions, dates and the real name.
fn extend(mut record: Vec<u8>, name: Option<&str>, date: Date, links: u32) -> io::Result<Vec<u8>> {
    let is_folder = record[25] == 2;
    let mode: u32 = if is_folder { 0o040_755 } else { 0o100_644 };
    record.extend(b"PX\x24\x01");
    for value in [mode, links, 0, 0] {
        record.extend(both_u32(value));
    }
    // Created, modified, accessed, attributes changed.
    record.extend(b"TF\x21\x01\x0F");
    record.extend([date; 4].concat());
    if let Some(name) = name {
        record.extend(b"NM");
        record.extend([(5 + name.len()).min(255) as u8, 1, 0]);
        record.extend(name.as_bytes());
    }
    if record.len() % 2 == 1 {
        record.push(0);
    }
    record[0] = u8::try_from(record.len()).map_err(|_| {
        io::Error::other(format!(
            "file name is too long: {}",
            name.unwrap_or_default()
        ))
    })?;
    Ok(record)
}

/// All entries of one folder, padded to whole sectors.
fn folder_records(
    folders: &[Folder],
    index: usize,
    files: &[File],
    places: &[(u64, u64)],
    created: Date,
) -> io::Result<Vec<u8>> {
    let folder = &folders[index];
    let entry = |name: &[u8], target: &Folder| {
        record(
            name,
            target.sector as u32,
            target.length as u32,
            created,
            true,
        )
    };
    let links = |f: &Folder| 2 + f.folders.len() as u32;

    let mut own = entry(&[0], folder);
    if index == 0 {
        // Announce the extensions. This must come first in the top folder.
        own.extend(b"SP\x07\x01\xBE\xEF\0");
        own.extend(b"ER\x12\x01\x0A\0\0\x01RRIP_1991A");
    }
    let parent = &folders[folder.parent];
    let mut records = vec![
        extend(own, None, created, links(folder))?,
        extend(entry(&[1], parent), None, created, links(parent))?,
    ];
    // Plain ISO names are too short for ours, so number them. Rock Ridge has the real ones.
    // Entries must be sorted by the plain name, so folders (D) go before files (F).
    for (name, &i) in &folder.folders {
        let plain = entry(format!("D{i:07}").as_bytes(), &folders[i]);
        records.push(extend(plain, Some(name), created, links(&folders[i]))?);
    }
    for (name, &i) in &folder.files {
        let (start, _) = places[i];
        let length = u32::try_from(files[i].size)
            .map_err(|_| io::Error::other(format!("file is too big: {name}")))?;
        let plain = record(
            format!("F{i:07}.;1").as_bytes(),
            (start / SECTOR as u64) as u32,
            length,
            files[i].modified,
            false,
        );
        records.push(extend(plain, Some(name), files[i].modified, 1)?);
    }

    let mut out = Vec::new();
    for record in records {
        // An entry may not cross into the next sector.
        if out.len() % SECTOR + record.len() > SECTOR {
            out.resize(out.len().next_multiple_of(SECTOR), 0);
        }
        out.extend(record);
    }
    out.resize(out.len().next_multiple_of(SECTOR), 0);
    Ok(out)
}

fn path_table(folders: &[Folder], big_endian: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, folder) in folders.iter().enumerate() {
        let name = if i == 0 {
            vec![0]
        } else {
            format!("D{i:07}").into_bytes()
        };
        let (sector, parent) = (folder.sector as u32, folder.parent as u16 + 1);
        out.extend([name.len() as u8, 0]);
        if big_endian {
            out.extend(sector.to_be_bytes());
            out.extend(parent.to_be_bytes());
        } else {
            out.extend(sector.to_le_bytes());
            out.extend(parent.to_le_bytes());
        }
        out.extend(&name);
        if name.len() % 2 == 1 {
            out.push(0);
        }
    }
    out
}

fn volume_descriptor(
    label: &str,
    top: &Folder,
    size: u64,
    table_length: usize,
    table_sectors: usize,
    created: Date,
) -> Vec<u8> {
    let mut out = vec![0; SECTOR];
    let mut put = |at: usize, bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"\x01CD001\x01");
    put(8, &[b' '; 64]);
    put(40, &label.as_bytes()[..label.len().min(32)]);
    put(80, &both_u32((size / SECTOR as u64) as u32));
    put(120, &both_u16(1));
    put(124, &both_u16(1));
    put(128, &both_u16(SECTOR as u16));
    put(132, &both_u32(table_length as u32));
    put(140, &18_u32.to_le_bytes());
    put(148, &(18 + table_sectors as u32).to_be_bytes());
    let (sector, length) = (top.sector as u32, top.length as u32);
    put(156, &record(&[0], sector, length, created, true));
    put(190, &[b' '; 623]);
    for at in [813, 830, 847, 864] {
        put(at, &[b'0'; 16]);
    }
    put(881, &[1]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATE: Date = [126, 12, 29, 11, 10, 16, 236];

    fn file(path: &str, size: usize) -> File {
        File {
            path: path.split('/').map(str::to_owned).collect(),
            size: size as u64,
            modified: DATE,
        }
    }

    /// Read a whole folder the way an operating system would: names, sizes and contents.
    fn walk(disc: &[u8], sector: usize, length: usize, at: &str, out: &mut Vec<(String, Vec<u8>)>) {
        let number = |r: &[u8], at: usize| {
            let little = u32::from_le_bytes(r[at..at + 4].try_into().unwrap());
            let big = u32::from_be_bytes(r[at + 4..at + 8].try_into().unwrap());
            assert_eq!(little, big);
            little as usize
        };
        let folder = &disc[sector * SECTOR..][..length];
        for sector in folder.chunks(SECTOR) {
            let mut rest = sector;
            while rest.first().is_some_and(|&length| length > 0) {
                let (record, next) = rest.split_at(usize::from(rest[0]));
                rest = next;
                let name_length = usize::from(record[32]);
                let mut fields = &record[(33 + name_length).next_multiple_of(2)..];
                let mut name = None;
                while fields.len() >= 4 {
                    let (field, next) = fields.split_at(usize::from(fields[2]));
                    fields = next;
                    if field.starts_with(b"NM") {
                        name = Some(String::from_utf8(field[5..].to_vec()).unwrap());
                    }
                }
                let Some(name) = name else { continue };
                let (start, size) = (number(record, 2), number(record, 10));
                let path = format!("{at}/{name}");
                if record[25] == 2 {
                    walk(disc, start, size, &path, out);
                } else {
                    out.push((path, disc[start * SECTOR..][..size].to_vec()));
                }
            }
        }
    }

    #[test]
    fn every_file_can_be_found_and_read() {
        // Enough files for a folder to need several sectors, plus awkward sizes.
        let mut files: Vec<File> = (0..60)
            .map(|i| file(&format!("IR202612/IR202612291110{i:02}.jpeg"), 1 + i * 100))
            .collect();
        files.push(file("Temperatures/IR202612/deep.tiff", SECTOR));
        files.push(file("IR202507/big.jpeg", SPACING as usize + 5));
        files.push(file("empty", 0));
        let content = |i: usize| vec![i as u8 + 1; files[i].size as usize];

        let disc = Disc::new("TC004 Mini", &files, DATE).unwrap();
        let size = disc.size() as usize;
        let read = |start: usize, length| {
            let needed: Vec<_> = disc
                .files_in(start as u64, length)
                .map(|i| (i, content(i)))
                .collect();
            let mut out = Vec::new();
            disc.append(&mut out, start as u64, length, &needed);
            out
        };
        let whole = read(0, size);
        assert_eq!(&whole[16 * SECTOR + 40..][..12], b"TC004 Mini  ");

        let mut found = Vec::new();
        let top = &whole[16 * SECTOR + 156..];
        let at = |i: usize| u32::from_le_bytes(top[i..i + 4].try_into().unwrap()) as usize;
        walk(&whole, at(2), at(10), "", &mut found);
        found.sort();
        let mut expected: Vec<_> = (0..files.len())
            .map(|i| (format!("/{}", files[i].path.join("/")), content(i)))
            .collect();
        expected.sort();
        assert!(found == expected);

        // Any slice matches the same part of the whole.
        for (start, length) in [
            (0, 10),
            (32_000, 9_000),
            (SPACING as usize - 3, 7),
            (size - 1, 1),
        ] {
            assert!(read(start, length) == whole[start..start + length]);
        }
    }

    #[test]
    fn fetches_only_what_is_read() {
        let files = [file("a", 10), file("b", 10), file("c", 10)];
        let disc = Disc::new("x", &files, DATE).unwrap();
        assert!(disc.files_in(0, SPACING as usize).is_empty());
        assert_eq!(disc.files_in(2 * SPACING, SPACING as usize), 1..2);
        assert!(disc.files_in(2 * SPACING + 10, 100).is_empty());
        assert_eq!(disc.files_in(0, disc.size() as usize), 0..3);
    }

    #[test]
    fn dates_are_in_utc() {
        let time: Timestamp = "2026-12-29T11:10:17-05:00".parse().unwrap();
        assert_eq!(date(time.try_into().unwrap()), [126, 12, 29, 16, 10, 17, 0]);
    }

    #[test]
    fn refuses_very_long_names() {
        assert!(Disc::new("x", &[file(&"n".repeat(200), 1)], DATE).is_err());
    }
}
