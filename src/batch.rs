//! Import and convert batches of photos. Check all destinations before writing.

use crate::camera::{Camera, Item};
use crate::export::{self, Options};
use crate::files::Folder;
use crate::thermal::Error as ThermalError;
use anyhow::{Context, Result, bail, ensure};
use std::fs;
use std::path::{Path, PathBuf};

pub async fn copy_all(camera: &Camera, root: &Path, options: Options) -> Result<()> {
    options.check_paths(camera.items.iter().map(|i| i.path.as_path()))?;
    let (mut copied, mut skipped, mut failed) = (0, 0, camera.unreadable);
    if failed > 0 {
        eprintln!("The camera could not describe {failed} item(s).");
    }
    for item in &camera.items {
        let target = root.join(&item.path);
        let result = match copy(camera, item, root).await {
            Ok(photo) => {
                if photo.new {
                    copied += 1;
                } else {
                    skipped += 1;
                }
                export_photo(&photo.folder, &target, &photo.bytes, options)
            }
            Err(error) if error.is::<mtp_rs::mtp::Error>() => {
                return Err(error.context(format!(
                    "lost contact with the camera after {copied} new photo(s). \
                     Run the command again to continue"
                )));
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            failed += 1;
            eprintln!("{}: {error:#}", target.display());
        }
    }
    println!(
        "Copied {copied} new photo(s) to {}. {skipped} were already there.",
        root.display()
    );
    check_failures(failed)
}

struct Photo {
    folder: Folder,
    bytes: Vec<u8>,
    new: bool,
}

async fn copy(camera: &Camera, item: &Item, root: &Path) -> Result<Photo> {
    let folder = Folder::import(root, item.path.parent().context("missing parent folder")?)?;
    let name = item.path.file_name().context("missing file name")?;
    let existing = folder.size(name)?;
    const CONFLICT: &str = "a different file with this name already exists, so it was left alone";
    ensure!(existing.is_none_or(|size| size == item.size), CONFLICT);
    let bytes = camera.download(item).await?;
    if existing.is_some() {
        ensure!(folder.read(name)? == bytes, CONFLICT);
    } else {
        folder.write(name, &bytes, item.modified(), false)?;
    }
    Ok(Photo {
        folder,
        bytes,
        new: existing.is_none(),
    })
}

pub fn convert(paths: &[PathBuf], options: Options) -> Result<()> {
    let mut photos = Vec::new();
    for path in paths {
        // Resolve directory aliases before comparing output paths across arguments.
        if path.is_dir() {
            photos.extend(
                photos_in(&path.canonicalize()?)?
                    .into_iter()
                    .map(|p| (p, true)),
            );
        } else {
            let absolute = std::path::absolute(path)?;
            let parent = absolute
                .parent()
                .context("missing parent folder")?
                .canonicalize()?;
            photos.push((
                parent.join(absolute.file_name().context("missing file name")?),
                false,
            ));
        }
    }
    options.check_paths(photos.iter().map(|(photo, _)| photo.as_path()))?;

    let (mut converted, mut without_data, mut failed) = (0, 0, 0);
    for (photo, is_folder) in photos {
        match convert_one(&photo, options) {
            Ok(()) => converted += 1,
            // Folders often hold other pictures too.
            Err(error) if is_folder && error.is::<ThermalError>() => without_data += 1,
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error:#}", photo.display());
            }
        }
    }
    println!("Read temperatures from {converted} photo(s).");
    if without_data > 0 {
        println!("Ignored {without_data} picture(s) without temperature data.");
    }
    check_failures(failed)
}

fn convert_one(photo: &Path, options: Options) -> Result<()> {
    let folder = Folder::open(photo.parent().context("missing parent folder")?)?;
    let bytes = folder.read(photo.file_name().context("missing file name")?)?;
    export_photo(&folder, photo, &bytes, options)
}

fn check_failures(failed: usize) -> Result<()> {
    if failed > 0 {
        bail!("{failed} photo(s) had problems");
    }
    Ok(())
}

/// Save a photo's temperatures beside it if asked to, and show a summary.
fn export_photo(folder: &Folder, photo: &Path, bytes: &[u8], options: Options) -> Result<()> {
    if let Some(summary) = export::export(folder, photo, bytes, options)? {
        println!(
            "{}  center {}  max {}  min {}",
            photo.file_name().unwrap_or_default().to_string_lossy(),
            degrees(summary.center),
            degrees(summary.max),
            degrees(summary.min),
        );
    }
    Ok(())
}

fn degrees(celsius: f32) -> String {
    format!("{celsius:.1}°C ({:.1}°F)", celsius * 1.8 + 32.0)
}

/// Find JPEGs in a folder and its subfolders, without following links.
fn photos_in(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut photos = Vec::new();
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        let entries = fs::read_dir(&folder)
            .with_context(|| format!("could not open {}", folder.display()))?;
        for entry in entries {
            let entry = entry?;
            let (path, kind) = (entry.path(), entry.file_type()?);
            let is_jpeg = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jpeg") || e.eq_ignore_ascii_case("jpg"));
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file() && is_jpeg {
                photos.push(path);
            }
        }
    }
    photos.sort();
    Ok(photos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::tests::{simulate, simulated};
    use crate::thermal::tests::photo;
    use std::time::{Duration, UNIX_EPOCH};
    use tempfile::TempDir;

    const PHOTOS: Options = Options {
        tiff: false,
        csv: false,
        force: false,
    };

    fn import_dirs(names: &[&str]) -> (TempDir, TempDir) {
        let source = tempfile::tempdir().unwrap();
        for &name in names {
            let path = source.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, name).unwrap();
        }
        (source, tempfile::tempdir().unwrap())
    }

    #[tokio::test]
    async fn copies_new_files_and_verifies_existing_files() {
        let (source, target) = import_dirs(&["IR202612/b.jpeg", "IR202507/a.jpeg"]);
        let camera = simulated(source.path()).await;
        let paths: Vec<_> = camera.items.iter().map(|i| i.path.clone()).collect();
        assert_eq!(
            paths,
            [Path::new("IR202507/a.jpeg"), Path::new("IR202612/b.jpeg")]
        );
        let item = &camera.items[0];
        let dest = target.path().join(&item.path);
        assert!(copy(&camera, item, target.path()).await.unwrap().new);
        assert_eq!(fs::read(&dest).unwrap(), b"IR202507/a.jpeg");
        assert_eq!(
            fs::metadata(&dest).unwrap().modified().ok(),
            item.modified()
        );
        assert!(!copy(&camera, item, target.path()).await.unwrap().new);
        for other in ["mine", "IR202507/z.jpeg"] {
            fs::write(&dest, other).unwrap();
            assert!(copy_all(&camera, target.path(), PHOTOS).await.is_err());
            assert_eq!(fs::read(&dest).unwrap(), other.as_bytes());
        }
        assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1);
        camera.close().await.unwrap();
    }

    #[tokio::test]
    async fn import_and_convert_verify_the_same_tiff_on_repeat_runs() {
        let (src, dest) = import_dirs(&[]);
        let name = "IR20261229154713.jpeg";
        let jpeg = photo(100, &[18_500; 256], 6);
        fs::write(src.path().join(name), &jpeg).unwrap();
        let camera = simulated(src.path()).await;
        let options = Options {
            tiff: true,
            ..PHOTOS
        };
        let local = dest.path().join(name);
        let tiff = local.with_extension("tiff");
        copy_all(&camera, dest.path(), options).await.unwrap();
        let good = fs::read(&tiff).unwrap();
        convert(std::slice::from_ref(&local), options).unwrap();

        fs::write(&tiff, []).unwrap();
        assert!(copy_all(&camera, dest.path(), options).await.is_err());
        assert!(convert(std::slice::from_ref(&local), options).is_err());
        assert_eq!(fs::metadata(&tiff).unwrap().len(), 0);

        // Rewriting the JPEG with identical bytes would change its timestamp.
        let modified = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(&local)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        copy_all(
            &camera,
            dest.path(),
            Options {
                force: true,
                ..options
            },
        )
        .await
        .unwrap();
        assert_eq!(fs::read(tiff).unwrap(), good);
        assert_eq!(fs::metadata(&local).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::read(local).unwrap(), jpeg);
        camera.close().await.unwrap();
    }

    #[tokio::test]
    async fn incomplete_list_still_copies_readable_files_and_fails() {
        let (src, dest) = import_dirs(&["a.jpeg", "b.jpeg"]);
        let camera = simulate(&[src.path()], &["b.jpeg"]).await.unwrap();
        assert_eq!(camera.unreadable, 1);
        assert!(copy_all(&camera, dest.path(), PHOTOS).await.is_err());
        assert_eq!(fs::read(dest.path().join("a.jpeg")).unwrap(), b"a.jpeg");
        camera.close().await.unwrap();
    }

    #[tokio::test]
    async fn ambiguous_exports_fail_before_copying_any_files() {
        let (src, dest) = import_dirs(&["a.jpeg", "a.jpg"]);
        let camera = simulated(src.path()).await;
        let options = Options {
            tiff: true,
            force: true,
            ..PHOTOS
        };
        let error = copy_all(&camera, dest.path(), options).await.unwrap_err();
        assert!(error.to_string().contains("a.tiff"));
        assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 0);
        camera.close().await.unwrap();
    }

    #[test]
    fn refuses_overlapping_inputs_and_outputs_before_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let jpg = dir.path().join("a.jpg");
        let jpeg = dir.path().join("a.jpeg");
        let tiff = dir.path().join("a.tiff");
        let original = photo(100, &[18_500; 256], 1);
        for p in [&jpg, &jpeg, &tiff] {
            fs::write(p, &original).unwrap();
        }
        let options = Options {
            tiff: true,
            csv: true,
            force: true,
        };
        for paths in [
            vec![dir.path().to_owned()],
            vec![jpg, jpeg],
            vec![tiff.clone()],
        ] {
            let error = convert(&paths, options).unwrap_err();
            assert!(error.to_string().contains("a.tiff"), "{error}");
            assert_eq!(fs::read(&tiff).unwrap(), original);
        }
    }
}
