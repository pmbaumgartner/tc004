//! Waits in the background and shows the camera in Finder whenever it is plugged in.

use crate::blocker::{Busy, Permission};
use crate::camera::{self, Camera};
use crate::command::run;
use crate::mount::{self, End, Stop};
use crate::session::Session;
use anyhow::Result;
use futures_core::Stream;
use jiff::ZonedDateTime;
use nusb::hotplug::HotplugWatch;
use std::future::poll_fn;
use std::pin::Pin;
use std::time::Duration;
use tokio::time::sleep;

/// How long to wait before trying again when another program is using the camera.
const RETRY: Duration = Duration::from_secs(5);

/// Show the camera each time it is plugged in, until asked to quit.
pub async fn watch() -> Result<()> {
    let mut stop = Stop::new()?;
    // Start listening before the first look, so that no camera slips through.
    let mut changes = nusb::watch_devices()?;
    // The connection we have finished with. It counts as new after it is plugged in again.
    let mut done = None;
    let mut told_busy = None;
    log("Waiting for the camera.");
    loop {
        let connection = camera::connection();
        let mut busy = false;
        if connection.is_some() && connection != done {
            match show(&mut stop).await {
                Ok((End::Stopped, _)) => return Ok(()),
                Ok((End::Import, _)) => {
                    done = None;
                    continue;
                }
                Ok((End::Ejected, shown)) => {
                    log("Ejected. Waiting for the camera to be plugged in again.");
                    done = shown;
                }
                Ok((End::Unplugged, shown)) => {
                    log("The camera was unplugged or turned off.");
                    done = shown;
                }
                Err(error) if error.is::<Busy>() => {
                    busy = true;
                    if told_busy != connection {
                        told_busy = connection;
                        complain(&error).await;
                    }
                }
                Err(error) => {
                    // Trying to connect may have restarted the connection. Let that
                    // settle, so that it does not count as plugging the camera in.
                    sleep(RETRY).await;
                    done = camera::connection();
                    if connection.is_some() && done.is_some() {
                        complain(&error).await;
                    } else {
                        log(&format!("The camera went away: {error:#}"));
                    }
                }
            }
        }
        tokio::select! {
            () = stop.requested() => return Ok(()),
            () = changed(&mut changes) => {}
            () = sleep(RETRY), if busy => {}
        }
    }
}

/// Show the camera until something ends it. Also returns the connection that was used.
async fn show(stop: &mut Stop) -> Result<(End, Option<nusb::DeviceId>)> {
    let mut session = Session::mount()?;
    let camera = Camera::open(Permission::UnlessShared).await?;
    let (connection, count) = (camera.connection, camera.items.len());
    let end = mount::mount(&mut session, camera, stop, |folder| {
        log(&format!(
            "Showing {count} photo(s) at {}.",
            folder.display()
        ));
    })
    .await?;
    if matches!(end, End::Import) {
        log("Ejected for import. Waiting for it to finish.");
        tokio::select! {
            () = stop.requested() => return Ok((End::Stopped, connection)),
            result = session.wait_for_import() => result?,
        }
    }
    Ok((end, connection))
}

/// Wait until any USB device is plugged in or unplugged.
async fn changed(changes: &mut HotplugWatch) {
    poll_fn(|context| Pin::new(&mut *changes).poll_next(context)).await;
}

fn log(message: &str) {
    println!(
        "{} {message}",
        ZonedDateTime::now().strftime("%Y-%m-%d %H:%M:%S")
    );
}

/// Report a problem in the log and as a notification, because nobody is watching a terminal.
async fn complain(error: &anyhow::Error) {
    let message = format!("{error:#}");
    log(&message);
    let script = [
        "-e",
        "on run argv",
        "-e",
        "display notification (item 1 of argv) with title \"TC004 Mini\"",
        "-e",
        "end run",
        &message,
    ];
    if let Err(error) = run("/usr/bin/osascript", &script).await {
        log(&format!("Could not show a notification: {error:#}"));
    }
}
