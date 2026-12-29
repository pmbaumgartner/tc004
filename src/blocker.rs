//! Finds out what stops us from using the camera on macOS, and gets past it.
//!
//! macOS starts a service called `ptpcamerad` for anything that looks like a
//! camera, and it takes the TC004 Mini for itself.
//! The service ignores polite requests to stop, but macOS restarts it when it is
//! needed, so stopping it by force does no lasting harm. It could interrupt an
//! import from another camera, though, so the user decides when that is allowed.

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fmt;
use std::io::{IsTerminal, Write};
use std::process::Command;

const SERVICE: &str = "/usr/libexec/ptpcamerad";

#[derive(Debug, PartialEq, Eq)]
pub enum Blocker {
    /// The macOS camera service.
    CameraService {
        pid: u32,
        /// Whether it is using another camera as well.
        shared: bool,
    },
    /// Any other program, by name. We never stop these.
    Program(String),
}

/// When the macOS camera service may be stopped.
#[derive(Clone, Copy)]
pub enum Permission {
    Ask,
    Always,
    /// Only while it is using no other camera.
    UnlessShared,
}

/// The camera works, but something else is using it for now.
#[derive(Debug)]
pub struct Busy(pub String);

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Busy {}

/// Look up which other program holds the camera. Always `None` on other systems.
pub fn find(usb_name: &str) -> Option<Blocker> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let usb = output(
        "/usr/sbin/ioreg",
        &["-r", "-c", "IOUSBHostDevice", "-l", "-w0", "-n", usb_name],
    )?;
    let (pid, name) = owner(&usb)?;
    if service_pids(&output("/bin/ps", &["-axo", "pid=,comm="])?).contains(&pid) {
        let all = output(
            "/usr/sbin/ioreg",
            &["-r", "-c", "IOUSBHostDevice", "-l", "-w0"],
        )?;
        Some(Blocker::CameraService {
            pid,
            shared: devices_held(&all, pid) > 1,
        })
    } else if pid == std::process::id() {
        None
    } else {
        Some(Blocker::Program(name))
    }
}

/// Check that the service may be stopped, and ask the user if needed.
pub fn may_stop_service(permission: Permission, shared: bool) -> Result<()> {
    match permission {
        Permission::Always => return Ok(()),
        Permission::UnlessShared if !shared => return Ok(()),
        Permission::UnlessShared => bail!(Busy(
            "macOS is using the camera, and another one at the same time".to_owned()
        )),
        Permission::Ask => {}
    }
    if !std::io::stdin().is_terminal() {
        bail!(
            "the macOS camera service (ptpcamerad) is using the camera. \
             Add --stop-camera-service to stop it for a moment."
        );
    }
    eprintln!("The macOS camera service (ptpcamerad) is using the camera.");
    eprintln!("It can be stopped for a moment, and macOS restarts it when needed.");
    eprintln!(
        "If Photos or Image Capture is importing from another device, let that finish first."
    );
    eprint!("Stop it now? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        bail!("the camera is still in use by macOS");
    }
    Ok(())
}

pub fn stop_service(pid: u32) -> Result<()> {
    // Check again: the number could belong to another program by now.
    let running = output("/bin/ps", &["-axo", "pid=,comm="]).context("could not run ps")?;
    if service_pids(&running).contains(&pid) {
        // This fails if the service has just quit, which is fine.
        Command::new("/bin/kill")
            .args(["-KILL", &pid.to_string()])
            .output()
            .context("could not stop ptpcamerad")?;
    }
    Ok(())
}

fn output(program: &str, arguments: &[&str]) -> Option<String> {
    let output = Command::new(program).args(arguments).output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Find the camera service in the output of `ps -axo pid=,comm=`.
fn service_pids(ps: &str) -> Vec<u32> {
    ps.lines()
        .filter_map(|line| line.trim().split_once(' '))
        .filter(|(_, command)| command.trim() == SERVICE)
        .filter_map(|(pid, _)| pid.parse().ok())
        .collect()
}

/// Count the USB devices that a program holds, from `ioreg` output for all devices.
fn devices_held(ioreg: &str, pid: u32) -> usize {
    let owned = format!("\"UsbExclusiveOwner\" = \"pid {pid},");
    let (mut device, mut held) = (None, HashSet::new());
    for line in ioreg.lines() {
        // Such as `+-o Name@00100000  <class IOUSBHostDevice, id 0x100237783, ...`.
        // A device behind a hub is listed twice, but its ID is the same.
        if let Some((_, rest)) = line.split_once("<class IOUSBHostDevice, id ") {
            device = rest.split(',').next();
        } else if line.contains(&owned) {
            held.insert(device);
        }
    }
    held.len()
}

/// Find the camera's owner in `ioreg` output: `"UsbExclusiveOwner" = "pid 123, name"`.
fn owner(ioreg: &str) -> Option<(u32, String)> {
    let (_, rest) = ioreg.split_once("\"UsbExclusiveOwner\" = \"pid ")?;
    let (owner, _) = rest.split_once('"')?;
    let (pid, name) = owner.split_once(", ")?;
    Some((pid.parse().ok()?, name.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_owner() {
        let ioreg = r#"
          |   "USB Product Name" = "Raysentek MTP"
          |   "UsbExclusiveOwner" = "pid 28169, ptpcamerad""#;
        assert_eq!(owner(ioreg), Some((28169, "ptpcamerad".into())));
        assert_eq!(owner("\"USB Product Name\" = \"Raysentek MTP\""), None);
    }

    #[test]
    fn counts_devices_held() {
        let ioreg = r#"
+-o Raysentek MTP@00100000  <class IOUSBHostDevice, id 0x1, registered>
  |   "UsbExclusiveOwner" = "pid 12, ptpcamerad"
  +-o Interface@0  <class IOUSBHostInterface, id 0x2, registered>
      "UsbExclusiveOwner" = "pid 12, ptpcamerad"
+-o Hub@00200000  <class IOUSBHostDevice, id 0x3, registered>
  +-o Phone@00210000  <class IOUSBHostDevice, id 0x4, registered>
      "UsbExclusiveOwner" = "pid 123, usbmuxd"
"#;
        assert_eq!(devices_held(ioreg, 12), 1);
        let two = ioreg.replace("pid 123, usbmuxd", "pid 12, ptpcamerad");
        // Listed again, this time without its hub.
        let again = r#"
+-o Phone@00210000  <class IOUSBHostDevice, id 0x4, registered>
    "UsbExclusiveOwner" = "pid 12, ptpcamerad""#;
        assert_eq!(devices_held(&(two + again), 12), 2);
    }

    #[test]
    fn stops_a_shared_service_only_when_told_to() {
        assert!(may_stop_service(Permission::Always, true).is_ok());
        assert!(may_stop_service(Permission::UnlessShared, false).is_ok());
        let error = may_stop_service(Permission::UnlessShared, true).unwrap_err();
        assert!(error.is::<Busy>());
    }

    #[test]
    fn matches_only_the_real_service() {
        let ps = "  123 /usr/libexec/ptpcamerad\n\
                  124 /tmp/ptpcamerad\n\
                  125 /usr/libexec/ptpcamerad-helper\n\
                  126 grep ptpcamerad\n";
        assert_eq!(service_pids(ps), [123]);
    }
}
