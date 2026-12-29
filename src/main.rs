mod blocker;
mod camera;
#[cfg(target_os = "macos")]
mod disc;
mod export;
#[cfg(target_os = "macos")]
mod mount;
mod thermal;
#[cfg(target_os = "macos")]
mod watch;

use anyhow::{Context, Result, bail};
use blocker::Permission;
use camera::{Camera, Outcome};
use clap::{Args, Parser, Subcommand};
use export::Options;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use thermal::{Error as ThermalError, Thermal};

/// Show the photos on a TOPDON TC004 Mini thermal camera in Finder.
///
/// Without a command, this does the same as `tc004 mount`.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    connection: Connection,
}

#[derive(Subcommand)]
enum Command {
    /// Show the camera as a read-only drive in Finder, until you eject it (macOS only)
    Mount {
        #[command(flatten)]
        connection: Connection,
    },
    /// Wait for the camera, and show it each time it is plugged in (macOS only)
    ///
    /// This is meant to run in the background. It stops the macOS camera service
    /// without asking when the service is in the way, but never while the service
    /// is using another camera too.
    Watch,
    /// Copy all new photos from the camera to a folder
    ///
    /// Nothing on the camera is changed. Photos you already have are skipped.
    Import {
        /// Where to put the photos [default: ~/Pictures/TC004-Mini]
        folder: Option<PathBuf>,
        /// Also save each photo's temperatures as a TIFF
        #[arg(long)]
        tiff: bool,
        #[command(flatten)]
        output: Output,
        #[command(flatten)]
        connection: Connection,
    },
    /// Save temperature TIFFs for photos that are already on this computer
    Convert {
        /// Photos, or folders to search for photos
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[command(flatten)]
        output: Output,
    },
}

#[derive(Args)]
struct Connection {
    /// On macOS, stop the system camera service without asking if it is in the way
    #[arg(long)]
    stop_camera_service: bool,
}

impl Connection {
    fn permission(&self) -> Permission {
        if self.stop_camera_service {
            Permission::Always
        } else {
            Permission::Ask
        }
    }
}

#[derive(Args)]
struct Output {
    /// Also save the temperatures as CSV, in degrees Celsius
    #[arg(long)]
    csv: bool,
    /// Replace TIFF and CSV files that already exist
    #[arg(long)]
    force: bool,
}

impl Output {
    fn options(&self, tiff: bool) -> Options {
        Options {
            tiff,
            csv: self.csv,
            force: self.force,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Mount {
        connection: cli.connection,
    });
    let result = match command {
        Command::Mount { connection } => mount(connection.permission()),
        Command::Watch => watch(),
        Command::Import {
            folder,
            tiff,
            output,
            connection,
        } => import(folder, connection.permission(), output.options(tiff)),
        Command::Convert { paths, output } => convert(&paths, output.options(true)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::main(flavor = "current_thread")]
async fn mount(permission: Permission) -> Result<()> {
    mount::once(Camera::open(permission).await?).await
}

#[cfg(target_os = "macos")]
#[tokio::main(flavor = "current_thread")]
async fn watch() -> Result<()> {
    watch::watch().await
}

#[cfg(not(target_os = "macos"))]
fn watch() -> Result<()> {
    mount(Permission::Ask)
}

#[cfg(not(target_os = "macos"))]
fn mount(_permission: Permission) -> Result<()> {
    bail!(
        "this works only on macOS. Look for the camera in your file manager, \
         or copy the photos with `tc004 import`."
    )
}

#[tokio::main(flavor = "current_thread")]
async fn import(folder: Option<PathBuf>, permission: Permission, options: Options) -> Result<()> {
    #[cfg(target_os = "macos")]
    let paused = watch::pause().await?;
    let result = copy_all(folder, permission, options).await;
    #[cfg(target_os = "macos")]
    if paused {
        watch::resume().await?;
    }
    result
}

async fn copy_all(folder: Option<PathBuf>, permission: Permission, options: Options) -> Result<()> {
    let folder = match folder {
        Some(folder) => folder,
        None => std::env::home_dir()
            .context("could not find your home folder; name a folder to import to")?
            .join("Pictures")
            .join("TC004-Mini"),
    };
    let camera = Camera::open(permission).await?;

    let (mut copied, mut skipped, mut failed) = (0, 0, 0);
    for item in &camera.items {
        let target = folder.join(&item.path);
        let result = match camera.copy(item, &target).await {
            Ok(Outcome::Copied) => {
                copied += 1;
                export_photo(&target, options)
            }
            Ok(Outcome::AlreadyThere) => {
                skipped += 1;
                export_photo(&target, options)
            }
            Ok(Outcome::Conflict) => Err(anyhow::anyhow!(
                "a different file with this name already exists, so it was left alone"
            )),
            // Later photos would fail too. Finished ones are skipped next time.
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
    if let Err(error) = camera.close().await {
        eprintln!("Warning: the camera did not disconnect cleanly: {error}");
    }

    println!(
        "Copied {copied} new photo(s) to {}. {skipped} were already there.",
        folder.display()
    );
    check_failures(failed)
}

fn convert(paths: &[PathBuf], options: Options) -> Result<()> {
    let (mut converted, mut without_data, mut failed) = (0, 0, 0);
    for path in paths {
        let is_folder = path.is_dir();
        let photos = if is_folder {
            photos_in(path)?
        } else {
            vec![path.clone()]
        };
        for photo in photos {
            match export_photo(&photo, options) {
                Ok(()) => converted += 1,
                // Folders often hold other pictures too.
                Err(error) if is_folder && error.is::<ThermalError>() => without_data += 1,
                Err(error) => {
                    failed += 1;
                    eprintln!("{}: {error:#}", photo.display());
                }
            }
        }
    }
    println!("Read temperatures from {converted} photo(s).");
    if without_data > 0 {
        println!("Ignored {without_data} picture(s) without temperature data.");
    }
    check_failures(failed)
}

fn check_failures(failed: usize) -> Result<()> {
    if failed > 0 {
        bail!("{failed} photo(s) had problems");
    }
    Ok(())
}

/// Save a photo's temperatures beside it if asked to, and show a summary.
fn export_photo(photo: &Path, options: Options) -> Result<()> {
    if !options.tiff && !options.csv {
        return Ok(());
    }
    let thermal = Thermal::from_jpeg(&fs::read(photo)?)?;
    if !export::export(photo, &thermal, options)?.is_empty() {
        println!(
            "{}  center {}  max {}  min {}",
            photo.file_name().unwrap_or_default().to_string_lossy(),
            degrees(thermal.center()),
            degrees(thermal.max()),
            degrees(thermal.min()),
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
