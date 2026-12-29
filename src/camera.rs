//! Reads photos from the camera over USB. Nothing here writes to the camera.

use crate::blocker::{self, Blocker, Busy, Permission};
use crate::export::write_whole;
use anyhow::{Context, Result, bail};
use jiff::{civil, tz::TimeZone};
use mtp_rs::mtp::{DateTime, Error, MtpDevice, ObjectHandle, ObjectInfo, Storage};
use mtp_rs::ptp::PtpDevice;
use nusb::{DeviceId, DeviceInfo, MaybeFuture};
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio::time::sleep;

/// USB vendor and product.
const USB_ID: (u16, u16) = (0x3474, 0x0020);
const USB_NAME: &str = "Raysentek MTP";
/// How often to try connecting before giving up.
const ATTEMPTS: u32 = 5;
/// How long to wait for each answer. The camera normally takes milliseconds.
const PATIENCE: Duration = Duration::from_secs(5);

/// An open camera and the files on it, oldest first.
pub struct Camera {
    device: MtpDevice,
    storages: Vec<Storage>,
    pub items: Vec<Item>,
    /// This USB connection. It changes when the camera is plugged in again.
    pub connection: Option<DeviceId>,
}

pub struct Item {
    storage: usize,
    handle: ObjectHandle,
    pub size: u64,
    modified: Option<DateTime>,
    /// Folder and name on the camera, such as `IR202612/IR20261229111017.jpeg`.
    pub path: PathBuf,
}

impl Item {
    /// The camera reports its own clock without a time zone, so read it as local time.
    pub fn modified(&self) -> Option<SystemTime> {
        local_time(&self.modified?)
    }
}

pub enum Outcome {
    Copied,
    AlreadyThere,
    /// A file with this name but another size exists. It was left alone.
    Conflict,
}

impl Camera {
    /// Connect to the camera and list its files.
    pub async fn open(mut permission: Permission) -> Result<Self> {
        let mut attempt = 0;
        loop {
            let error = match Self::try_open().await {
                Ok(camera) => return Ok(camera),
                Err(error) => error,
            };
            attempt += 1;
            // Anything but an error from the camera itself is final.
            let Some(cause) = error.downcast_ref::<Error>() else {
                return Err(error);
            };
            if attempt >= ATTEMPTS {
                return Err(explain(error));
            }
            if !cause.is_exclusive_access() {
                if attempt == 1 {
                    Self::wake().await;
                } else {
                    eprintln!(
                        "The camera is not responding properly. Restarting its connection..."
                    );
                    Self::reconnect().await;
                }
                continue;
            }
            match blocker::find(USB_NAME) {
                Some(Blocker::Program(name)) => bail!(Busy(format!(
                    "{name} is using the camera. Quit it, or eject the camera in Finder, \
                     and try again"
                ))),
                Some(Blocker::CameraService { pid, shared }) => {
                    blocker::may_stop_service(permission, shared)?;
                    if matches!(permission, Permission::Ask) {
                        permission = Permission::Always;
                    }
                    blocker::stop_service(pid)?;
                    // Reconnect at once: macOS restarts the service about a second later.
                    sleep(Duration::from_millis(100)).await;
                }
                // It was released just now, or this is not macOS.
                None => sleep(Duration::from_millis(500)).await,
            }
        }
    }

    /// Make a confused camera listen again.
    ///
    /// After the macOS camera service has used it, the camera may refuse to start
    /// a session until someone asks what kind of device it is. If this fails, the
    /// next attempt to connect will say why.
    async fn wake() {
        sleep(Duration::from_millis(200)).await;
        if let Ok(Some(location)) = Self::find()
            && let Ok(device) = PtpDevice::builder()
                .timeout(PATIENCE)
                .open_by_location(location)
                .await
        {
            let _ = device.get_device_info().await;
        }
    }

    /// Restart the USB connection, like unplugging the camera and plugging it in again.
    ///
    /// This revives a camera that has stopped answering. As above, the next attempt
    /// reports any failure.
    async fn reconnect() {
        let Some(found) = usb_device() else {
            return;
        };
        if let Ok(device) = found.open().wait() {
            let _ = device.reset().wait();
        }
        // Give it time to disappear and come back.
        for _ in 0..5 {
            sleep(Duration::from_secs(1)).await;
            if matches!(Self::find(), Ok(Some(_))) {
                break;
            }
        }
    }

    /// Find the USB location of the first TC004 Mini.
    fn find() -> Result<Option<u64>, Error> {
        Ok(MtpDevice::list_devices()?
            .into_iter()
            .find(|d| (d.vendor_id, d.product_id) == USB_ID)
            .map(|d| d.location_id))
    }

    async fn try_open() -> Result<Self> {
        let Some(location) = Self::find()? else {
            bail!("no TC004 Mini found. Plug it in and turn it on.");
        };
        let device = MtpDevice::builder()
            .timeout(PATIENCE)
            .open_by_location(location)
            .await
            .context("could not open the camera")?;
        let mut camera = Self::with_device(device).await?;
        camera.connection = usb_device().map(|d| d.id());
        Ok(camera)
    }

    async fn with_device(device: MtpDevice) -> Result<Self> {
        let storages = device
            .storages()
            .await
            .context("could not read the camera's storage")?;
        let items = list(&storages).await?;
        Ok(Self {
            device,
            storages,
            items,
            connection: None,
        })
    }

    pub async fn close(self) -> Result<(), Error> {
        drop(self.storages);
        self.device.close().await
    }

    /// Read one whole file.
    pub async fn download(&self, item: &Item) -> Result<Vec<u8>> {
        let bytes = self.storages[item.storage]
            .download_to_vec(item.handle)
            .await?;
        if bytes.len() as u64 != item.size {
            bail!("got {} of {} bytes", bytes.len(), item.size);
        }
        Ok(bytes)
    }

    /// Copy one file unless it is already there.
    pub async fn copy(&self, item: &Item, target: &Path) -> Result<Outcome> {
        if let Ok(existing) = fs::symlink_metadata(target) {
            return Ok(if existing.len() == item.size {
                Outcome::AlreadyThere
            } else {
                Outcome::Conflict
            });
        }
        let bytes = self.download(item).await?;
        if let Some(folder) = target.parent() {
            fs::create_dir_all(folder)
                .with_context(|| format!("could not create {}", folder.display()))?;
        }
        write_whole(target, &bytes)?;
        if let Some(time) = item.modified() {
            File::options()
                .write(true)
                .open(target)?
                .set_modified(time)?;
        }
        Ok(Outcome::Copied)
    }
}

fn usb_device() -> Option<DeviceInfo> {
    let mut devices = nusb::list_devices().wait().ok()?;
    devices.find(|d| (d.vendor_id(), d.product_id()) == USB_ID)
}

/// The current USB connection, if the camera is plugged in and on.
#[cfg(target_os = "macos")]
pub fn connection() -> Option<DeviceId> {
    usb_device().map(|d| d.id())
}

/// Whether another program holds the camera.
#[cfg(target_os = "macos")]
pub fn is_taken() -> bool {
    matches!(blocker::find(USB_NAME), Some(Blocker::Program(_)))
}

/// Add advice to errors that the user can do something about.
fn explain(error: anyhow::Error) -> anyhow::Error {
    let advice = match error.downcast_ref::<Error>() {
        Some(e) if e.is_permission_denied() => format!(
            "this account may not use the camera. On Linux, add a udev rule for USB device \
             {:04x}:{:04x}",
            USB_ID.0, USB_ID.1
        ),
        Some(e) if e.is_exclusive_access() => {
            "another program is using the camera. Quit it and try again".to_owned()
        }
        _ => "the camera is not responding properly. Unplug it, plug it in again, and retry"
            .to_owned(),
    };
    error.context(advice)
}

async fn list(storages: &[Storage]) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    for (index, storage) in storages.iter().enumerate() {
        let found = storage
            .collect_objects_recursive(None)
            .await
            .context("could not list the photos")?;
        if !found.skipped.is_empty() {
            eprintln!(
                "Warning: the camera could not describe {} file(s).",
                found.skipped.len()
            );
        }
        let folders: HashMap<ObjectHandle, &ObjectInfo> = found
            .objects
            .iter()
            .filter(|o| o.is_folder())
            .map(|o| (o.handle, o))
            .collect();
        for object in found.objects.iter().filter(|o| o.is_file()) {
            items.push(Item {
                storage: index,
                handle: object.handle,
                size: object.size,
                modified: object.modified,
                path: relative_path(object, &folders)?,
            });
        }
    }
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(items)
}

fn relative_path(
    object: &ObjectInfo,
    folders: &HashMap<ObjectHandle, &ObjectInfo>,
) -> Result<PathBuf> {
    let mut names = vec![safe_name(&object.filename)?];
    let mut parent = object.parent;
    while let Some(folder) = folders.get(&parent) {
        names.push(safe_name(&folder.filename)?);
        parent = folder.parent;
        if names.len() > 32 {
            bail!("the camera's folders are nested too deeply");
        }
    }
    Ok(names.into_iter().rev().collect())
}

/// Accept only plain names, so that a file can never land outside the destination.
fn safe_name(name: &str) -> Result<&str> {
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(only)), None) if only == name && !name.contains(['/', '\\']) => {
            Ok(name)
        }
        _ => bail!("the camera has a file with an unsafe name: {name:?}"),
    }
}

fn local_time(at: &DateTime) -> Option<SystemTime> {
    let part = |value: u8| i8::try_from(value).ok();
    let civil = civil::DateTime::new(
        i16::try_from(at.year).ok()?,
        part(at.month)?,
        part(at.day)?,
        part(at.hour)?,
        part(at.minute)?,
        part(at.second)?,
        0,
    )
    .ok()?;
    let timestamp = TimeZone::system().to_timestamp(civil).ok()?;
    SystemTime::try_from(timestamp).ok()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use mtp_rs::virtual_device::{VirtualDeviceConfig, VirtualStorageConfig};

    pub async fn simulated(files: &Path) -> Camera {
        let config = VirtualDeviceConfig {
            storages: vec![VirtualStorageConfig {
                description: "storage".into(),
                capacity: 1 << 29,
                backing_dir: files.to_owned(),
                read_only: true,
            }],
            watch_backing_dirs: false,
            ..Default::default()
        };
        let device = MtpDevice::builder().open_virtual(config).await.unwrap();
        Camera::with_device(device).await.unwrap()
    }

    #[tokio::test]
    async fn copies_new_files_and_never_overwrites() {
        let (source, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for name in ["IR202612/b.jpeg", "IR202507/a.jpeg"] {
            let path = source.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, name).unwrap();
        }
        let camera = simulated(source.path()).await;
        let paths: Vec<_> = camera.items.iter().map(|i| i.path.clone()).collect();
        assert_eq!(
            paths,
            [Path::new("IR202507/a.jpeg"), Path::new("IR202612/b.jpeg")]
        );

        let item = &camera.items[0];
        let copy = target.path().join(&item.path);
        assert!(matches!(
            camera.copy(item, &copy).await,
            Ok(Outcome::Copied)
        ));
        assert_eq!(fs::read(&copy).unwrap(), b"IR202507/a.jpeg");
        assert_eq!(
            fs::metadata(&copy).unwrap().modified().ok(),
            item.modified()
        );
        assert!(matches!(
            camera.copy(item, &copy).await,
            Ok(Outcome::AlreadyThere)
        ));

        fs::write(&copy, "mine").unwrap();
        assert!(matches!(
            camera.copy(item, &copy).await,
            Ok(Outcome::Conflict)
        ));
        assert_eq!(fs::read(&copy).unwrap(), b"mine");
        // No temporary files are left behind.
        assert_eq!(fs::read_dir(copy.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn refuses_names_that_escape_the_folder() {
        assert!(safe_name("IR20261229111017.jpeg").is_ok());
        for bad in ["", ".", "..", "../x", "/etc/passwd", "a/b", "a\\b", "a/"] {
            assert!(safe_name(bad).is_err(), "{bad:?}");
        }
    }
}
