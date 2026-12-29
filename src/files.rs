//! Check names before a batch and publish complete files in their destination folder.

use anyhow::{Context, Result, bail, ensure};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

#[cfg(unix)]
use rustix::fs::{self as at, AtFlags, Mode, OFlags};

/// Reject duplicate files and file/folder conflicts, including across camera stores.
/// Use case-insensitive names so the same plan works on a typical Mac.
pub fn unique(paths: impl IntoIterator<Item = PathBuf>) -> Result<()> {
    let mut files = HashSet::new();
    for path in paths {
        let key = match path.to_str() {
            Some(s) => PathBuf::from(s.to_lowercase()),
            None => PathBuf::from(path.as_os_str().to_ascii_lowercase()),
        };
        ensure!(
            files.insert(key),
            "more than one file would use {}",
            path.display()
        );
    }
    for path in &files {
        if let Some(parent) = path.ancestors().skip(1).find(|p| files.contains(*p)) {
            bail!("{} would be both a file and a folder", parent.display());
        }
    }
    Ok(())
}

/// On Unix keep the directory open across the USB transfer. All file operations
/// are relative to this handle, even if a folder is replaced with a link.
pub struct Folder {
    #[cfg(unix)]
    dir: File,
    #[cfg(not(unix))]
    path: PathBuf,
}

impl Folder {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            dir: File::open(path)?,
            #[cfg(not(unix))]
            path: path.to_owned(),
        })
    }

    /// Only the root is chosen by the user. Never follow links in camera paths.
    pub fn import(root: &Path, relative: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let mut folder = Self::open(root)?;
        for part in relative.components() {
            let Component::Normal(name) = part else {
                bail!("invalid camera folder {}", relative.display());
            };
            folder = folder.child(name).with_context(|| {
                format!(
                    "could not open {} as a plain folder",
                    root.join(relative).display()
                )
            })?;
        }
        Ok(folder)
    }

    #[cfg(unix)]
    fn child(&self, name: &OsStr) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let open = || at::openat(&self.dir, name, flags, Mode::empty());
        let dir = match open() {
            Err(rustix::io::Errno::NOENT) => {
                match at::mkdirat(&self.dir, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(e) => return Err(e.into()),
                }
                open()?
            }
            other => other?,
        };
        Ok(Self { dir: dir.into() })
    }

    #[cfg(not(unix))]
    fn child(&self, name: &OsStr) -> io::Result<Self> {
        let path = self.path.join(name);
        match fs::create_dir(&path) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(io::Error::other("expected a plain folder"));
        }
        Self::open(&path)
    }

    /// Absence is fine. Never treat a link or special file as an existing photo.
    pub fn size(&self, name: &OsStr) -> io::Result<Option<u64>> {
        #[cfg(unix)]
        let info = at::statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .map(|s| {
                (
                    at::FileType::from_raw_mode(s.st_mode) == at::FileType::RegularFile,
                    s.st_size as u64,
                )
            })
            .map_err(io::Error::from);
        #[cfg(not(unix))]
        let info = fs::symlink_metadata(self.path.join(name)).map(|m| (m.is_file(), m.len()));
        match info {
            Ok((true, size)) => Ok(Some(size)),
            Ok(_) => Err(io::Error::other(format!(
                "{} is not a plain file",
                name.display()
            ))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn read(&self, name: &OsStr) -> io::Result<Vec<u8>> {
        #[cfg(unix)]
        let mut file = File::from(at::openat(
            &self.dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        #[cfg(not(unix))]
        let mut file = File::open(self.path.join(name))?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a plain file"));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Set the timestamp before publishing. If another writer wins the race,
    /// leave its file alone unless the user asked to replace an export.
    pub fn write(
        &self,
        name: &OsStr,
        bytes: &[u8],
        modified: Option<SystemTime>,
        replace: bool,
    ) -> io::Result<()> {
        let tmp = format!(".tc004-{:016x}.part", getrandom::u64()?);
        let tmp = OsStr::new(&tmp);
        #[cfg(unix)]
        let mut file = File::from(at::openat(
            &self.dir,
            tmp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o666),
        )?);
        #[cfg(not(unix))]
        let mut file = File::create_new(self.path.join(tmp))?;
        let result = (|| {
            file.write_all(bytes)?;
            if let Some(time) = modified {
                file.set_modified(time)?;
            }
            drop(file);
            if replace {
                self.size(name)?;
            }
            self.publish(tmp, name, replace)
        })();
        if result.is_err() {
            self.remove_temp(tmp);
        }
        result
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn publish(&self, tmp: &OsStr, name: &OsStr, replace: bool) -> io::Result<()> {
        let flags = if replace {
            at::RenameFlags::empty()
        } else {
            at::RenameFlags::NOREPLACE
        };
        at::renameat_with(&self.dir, tmp, &self.dir, name, flags)?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn publish(&self, tmp: &OsStr, name: &OsStr, replace: bool) -> io::Result<()> {
        if replace {
            #[cfg(unix)]
            at::renameat(&self.dir, tmp, &self.dir, name)?;
            #[cfg(not(unix))]
            fs::rename(self.path.join(tmp), self.path.join(name))?;
        } else {
            // Creating a hard link never replaces an existing file.
            #[cfg(unix)]
            at::linkat(&self.dir, tmp, &self.dir, name, AtFlags::empty())?;
            #[cfg(not(unix))]
            fs::hard_link(self.path.join(tmp), self.path.join(name))?;
            self.remove_temp(tmp);
        }
        Ok(())
    }

    fn remove_temp(&self, tmp: &OsStr) {
        #[cfg(unix)]
        let result = at::unlinkat(&self.dir, tmp, AtFlags::empty()).map_err(io::Error::from);
        #[cfg(not(unix))]
        let result = fs::remove_file(self.path.join(tmp));
        if let Err(error) = result
            && error.kind() != ErrorKind::NotFound
        {
            eprintln!("Could not remove {}: {error}", tmp.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_file_and_folder_collisions_in_either_order() {
        for names in [["a", "a/b"], ["a/b", "a"], ["a", "A"]] {
            assert!(unique(names.map(PathBuf::from)).is_err());
        }
    }

    #[test]
    fn writes_only_its_own_temporary_file_and_never_replaces_by_default() {
        let root = tempfile::tempdir().unwrap();
        let folder = Folder::open(root.path()).unwrap();
        let name = OsStr::new("a.jpeg");
        let part = root.path().join("a.jpeg.part");
        fs::write(&part, "mine").unwrap();
        folder.write(name, b"first", None, false).unwrap();
        assert_eq!(
            folder
                .write(name, b"second", None, false)
                .unwrap_err()
                .kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(folder.read(name).unwrap(), b"first");
        folder.write(name, b"third", None, true).unwrap();
        assert_eq!(folder.read(name).unwrap(), b"third");
        assert_eq!(fs::read(part).unwrap(), b"mine");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn never_follows_links_in_month_folders_or_output_files() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let month = root.path().join("IR202612");
        let folder = Folder::import(root.path(), Path::new("IR202612")).unwrap();
        let moved = root.path().join("moved");
        fs::rename(&month, &moved).unwrap();
        symlink(other.path(), &month).unwrap();
        assert!(Folder::import(root.path(), Path::new("IR202612")).is_err());
        let name = OsStr::new("a.jpeg");
        let original = other.path().join("mine");
        fs::write(&original, "unchanged").unwrap();
        symlink(&original, moved.join("a.jpeg.part")).unwrap();
        folder.write(name, b"photo", None, false).unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"unchanged");
        assert!(!other.path().join(name).exists());
        assert_eq!(fs::read(moved.join(name)).unwrap(), b"photo");
        let output = OsStr::new("a.tiff");
        symlink(name, moved.join(output)).unwrap();
        assert!(folder.write(output, b"export", None, true).is_err());
        assert_eq!(folder.read(name).unwrap(), b"photo");
    }
}
