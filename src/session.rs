//! Coordinate mounts and imports for the current macOS user.
//!
//! Both operations hold the camera lock. An importer first locks the request
//! file, so the mount owner can eject its own image and release the camera.
//! Process exit releases both locks, including after an interrupted import.

use crate::blocker::Busy;
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::OFlags;
use rustix::process::geteuid;
use std::fs::{self, File, TryLockError};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::time::sleep;

const POLL: Duration = Duration::from_millis(250);

pub struct Session {
    camera: File,
    request: File,
}

impl Session {
    fn open() -> Result<Self> {
        let home = std::env::home_dir().context("could not find your home folder")?;
        Self::in_folder(&home.join("Library/Application Support/tc004"))
    }

    fn in_folder(dir: &Path) -> Result<Self> {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir)?;
        let meta = fs::symlink_metadata(dir)?;
        ensure!(
            meta.is_dir() && meta.uid() == geteuid().as_raw() && meta.mode() & 0o077 == 0,
            "{} must be a private folder owned by you",
            dir.display()
        );
        let open = |name: &str| -> Result<File> {
            let file = File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .mode(0o600)
                .custom_flags(OFlags::NOFOLLOW.bits() as i32)
                .open(dir.join(name))?;
            let meta = file.metadata()?;
            ensure!(
                meta.is_file()
                    && meta.nlink() == 1
                    && meta.uid() == geteuid().as_raw()
                    && meta.mode() & 0o077 == 0,
                "invalid session file {}",
                dir.join(name).display()
            );
            Ok(file)
        };
        Ok(Self {
            camera: open("camera.lock")?,
            request: open("import.lock")?,
        })
    }

    pub fn mount() -> Result<Self> {
        Self::open()?.claim()
    }

    fn claim(self) -> Result<Self> {
        if !try_lock(&self.camera)? || self.import_requested()? {
            bail!(Busy("Another tc004 command is using the camera.".into()));
        }
        Ok(self)
    }

    pub async fn import() -> Result<Self> {
        Self::open()?.request_camera().await
    }

    async fn request_camera(self) -> Result<Self> {
        ensure!(try_lock(&self.request)?, "another import is running");
        for _ in 0..60 {
            if try_lock(&self.camera)? {
                return Ok(self);
            }
            sleep(POLL).await;
        }
        bail!("the other tc004 command did not release the camera")
    }

    pub fn import_requested(&self) -> Result<bool> {
        locked_elsewhere(&self.request)
    }

    pub async fn wait_for_import(self) -> Result<()> {
        drop(self.camera);
        while locked_elsewhere(&self.request)? {
            sleep(POLL).await;
        }
        Ok(())
    }

    /// Remember exactly which image to clean up if this process crashes.
    pub fn record(&mut self, url: &str) -> Result<()> {
        self.camera.rewind()?;
        self.camera.set_len(0)?;
        self.camera.write_all(url.as_bytes())?;
        Ok(())
    }

    pub fn previous(&mut self) -> Result<String> {
        self.camera.rewind()?;
        let mut url = String::new();
        self.camera.read_to_string(&mut url)?;
        Ok(url)
    }
}

fn locked_elsewhere(file: &File) -> Result<bool> {
    if !try_lock(file)? {
        return Ok(true);
    }
    file.unlock()?;
    Ok(false)
}

fn try_lock(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_mount_owner_yields_and_resumes_on_import_exit() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Session::in_folder(&dir.path().join("tc004")).unwrap();
        let mounted = open().claim().unwrap();
        assert!(open().claim().is_err());
        assert!(!mounted.import_requested().unwrap());
        let import = tokio::spawn(open().request_camera());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !mounted.import_requested().unwrap() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("importer did not request the camera");
        assert!(open().request_camera().await.is_err());
        let resume = tokio::spawn(mounted.wait_for_import());
        let importing = import.await.unwrap().unwrap();
        assert!(!resume.is_finished());
        assert!(open().claim().is_err());
        drop(importing);
        resume.await.unwrap().unwrap();
        assert!(open().claim().is_ok());
    }

    #[test]
    fn a_crash_leaves_the_exact_image_for_the_next_owner() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            Session::in_folder(&dir.path().join("tc004"))
                .unwrap()
                .claim()
                .unwrap()
        };
        open().record("specific image").unwrap();
        let mut owner = open();
        assert_eq!(owner.previous().unwrap(), "specific image");
        owner.record("").unwrap();
        assert_eq!(owner.previous().unwrap(), "");
    }
}
