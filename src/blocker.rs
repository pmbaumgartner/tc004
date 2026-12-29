//! Finds out what stops us from using the camera on macOS, and gets past it.
//!
//! macOS starts a service called `ptpcamerad` for anything that looks like a
//! camera, and it takes the TC004 Mini for itself.
//! The service ignores polite requests to stop, but macOS restarts it when it is
//! needed, so stopping it by force does no lasting harm. It could interrupt an
//! import from another camera, though, so the user decides when that is allowed.

use crate::command::run;
use anyhow::{Result, bail};
use std::fmt;
use std::io::{IsTerminal, Write};

const SERVICE: &str = "/usr/libexec/ptpcamerad";

#[derive(Debug, PartialEq, Eq)]
struct Service {
    pid: u32,
    device: u64,
    /// Whether the service holds another camera as well.
    shared: bool,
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

/// Return whether we stopped the camera service. Recheck ownership after
/// prompting, including whether the service is now using another device.
pub async fn release(usb_name: &str, permission: &mut Permission) -> Result<bool> {
    if !cfg!(target_os = "macos") {
        return Ok(false);
    }
    let Some(blocker) = find(usb_name).await? else {
        return Ok(false);
    };
    may_stop_service(*permission, blocker.shared)?;
    if find(usb_name).await?.as_ref() != Some(&blocker) {
        bail!(Busy("Camera ownership changed. Try again.".into()));
    }
    run("/bin/kill", &["-KILL", &blocker.pid.to_string()]).await?;
    if matches!(permission, Permission::Ask) {
        *permission = Permission::Always;
    }
    Ok(true)
}

async fn find(usb_name: &str) -> Result<Option<Service>> {
    let inspect = async {
        let all = run(
            "/usr/sbin/ioreg",
            &["-r", "-c", "IOUSBHostDevice", "-l", "-w0"],
        )
        .await?;
        let processes = run("/bin/ps", &["-axo", "pid=,comm="]).await?;
        identify(usb_name, &all, &processes)
    };
    inspect
        .await
        .map_err(|e| Busy(format!("Could not verify camera ownership: {e:#}")).into())
}

/// Identify the camera and every device held by its owner from the same snapshot.
/// A device behind a hub may appear twice with the same registry ID.
fn identify(usb_name: &str, usb: &str, ps: &str) -> Result<Option<Service>> {
    let mut target = None;
    let mut owners = Vec::new();
    let mut device = None;
    for line in usb.lines() {
        if let Some((header, id)) = line.split_once("<class IOUSBHostDevice, id ") {
            let id = id
                .split(',')
                .next()
                .and_then(|s| s.strip_prefix("0x"))
                .and_then(|s| u64::from_str_radix(s, 16).ok());
            let Some(id) = id else {
                bail!("unrecognized USB device")
            };
            device = Some(id);
            if header
                .split_once("+-o ")
                .and_then(|(_, s)| s.split_once('@'))
                .is_some_and(|(name, _)| name == usb_name)
            {
                if target.is_some_and(|other| other != id) {
                    bail!("more than one {usb_name} device");
                }
                target = Some(id);
            }
        } else if line.contains("\"UsbExclusiveOwner\"") {
            let Some((pid, name)) = owner(line) else {
                bail!("unrecognized USB owner");
            };
            let Some(id) = device else {
                bail!("unrecognized USB device")
            };
            owners.push((id, pid, name));
        }
    }
    let Some(target) = target else {
        bail!("expected one {usb_name} device");
    };
    let mut camera = owners.iter().filter(|(id, _, _)| *id == target);
    let Some((_, pid, name)) = camera.next() else {
        return Ok(None);
    };
    if *pid == 0 || *pid > i32::MAX as u32 || camera.any(|(_, other, _)| other != pid) {
        bail!("ambiguous USB owner");
    }
    if *pid == std::process::id() {
        return Ok(None);
    }
    if service_pids(ps).contains(pid) {
        let shared = owners
            .iter()
            .any(|(id, other, _)| id != &target && other == pid);
        Ok(Some(Service {
            pid: *pid,
            device: target,
            shared,
        }))
    } else {
        bail!("{name} is using the camera. Quit it, or eject the camera in Finder, and try again")
    }
}

/// Check that the service may be stopped, and ask the user if needed.
fn may_stop_service(permission: Permission, shared: bool) -> Result<()> {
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

/// Find the camera service in the output of `ps -axo pid=,comm=`.
fn service_pids(ps: &str) -> Vec<u32> {
    ps.lines()
        .filter_map(|line| line.trim().split_once(' '))
        .filter(|(_, command)| command.trim() == SERVICE)
        .filter_map(|(pid, _)| pid.parse().ok())
        .collect()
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
    fn requires_the_specific_camera_and_detects_other_devices() {
        let ioreg = r#"
+-o Raysentek MTP@00100000  <class IOUSBHostDevice, id 0x1, registered>
  |   "UsbExclusiveOwner" = "pid 12, ptpcamerad"
  +-o Interface@0  <class IOUSBHostInterface, id 0x2, registered>
      "UsbExclusiveOwner" = "pid 12, ptpcamerad"
+-o Hub@00200000  <class IOUSBHostDevice, id 0x3, registered>
  +-o Phone@00210000  <class IOUSBHostDevice, id 0x4, registered>
      "UsbExclusiveOwner" = "pid 123, usbmuxd"
"#;
        let inspect = |usb: &str| identify("Raysentek MTP", usb, "12 /usr/libexec/ptpcamerad");
        assert!(matches!(
            inspect(ioreg),
            Ok(Some(Service {
                pid: 12,
                device: 1,
                shared: false
            }))
        ));
        assert!(inspect("").is_err());
        assert!(inspect(&ioreg.replace("Raysentek MTP", "Other")).is_err());
        assert!(inspect(&ioreg.replace("0x1,", "?,")).is_err());
        assert!(identify("Raysentek MTP", ioreg, "12 /tmp/ptpcamerad").is_err());
        let two = ioreg.replace("pid 123, usbmuxd", "pid 12, ptpcamerad");
        // Listed again, this time without its hub.
        let again = r#"
+-o Phone@00210000  <class IOUSBHostDevice, id 0x4, registered>
    "UsbExclusiveOwner" = "pid 12, ptpcamerad""#;
        assert!(inspect(again).is_err());
        assert!(matches!(
            inspect(&(two + again)),
            Ok(Some(Service { shared: true, .. }))
        ));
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
