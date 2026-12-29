mod batch;
mod blocker;
mod camera;
mod command;
#[cfg(target_os = "macos")]
mod disc;
mod export;
mod files;
#[cfg(target_os = "macos")]
mod mount;
#[cfg(target_os = "macos")]
mod session;
mod thermal;
#[cfg(target_os = "macos")]
mod watch;

use anyhow::{Context, Result};
use blocker::Permission;
use camera::Camera;
use clap::{Args, Parser, Subcommand};
use export::Options;
use std::path::PathBuf;
use std::process::ExitCode;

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
    /// Nothing on the camera is changed. Existing photos are checked byte for byte.
    /// Files that differ are left alone and reported as conflicts.
    Import {
        /// Where to put the photos [default: ~/Pictures/TC004-Mini]
        folder: Option<PathBuf>,
        /// Also save a color TIFF with the full temperature grid embedded
        #[arg(long)]
        tiff: bool,
        #[command(flatten)]
        output: Output,
        #[command(flatten)]
        connection: Connection,
    },
    /// Create color TIFFs with embedded temperatures from local photos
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
        Command::Convert { paths, output } => batch::convert(&paths, output.options(true)),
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
    mount::once(permission).await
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
    anyhow::bail!(
        "this works only on macOS. Look for the camera in your file manager, \
         or copy the photos with `tc004 import`."
    )
}

#[tokio::main(flavor = "current_thread")]
async fn import(folder: Option<PathBuf>, permission: Permission, options: Options) -> Result<()> {
    #[cfg(target_os = "macos")]
    let _session = mount::for_import().await?;
    let folder = match folder {
        Some(folder) => folder,
        None => std::env::home_dir()
            .context("could not find your home folder; name a folder to import to")?
            .join("Pictures")
            .join("TC004-Mini"),
    };
    let camera = Camera::open(permission).await?;

    let result = batch::copy_all(&camera, &folder, options).await;
    if let Err(error) = camera.close().await {
        eprintln!("Warning: the camera did not disconnect cleanly: {error}");
    }
    result
}
