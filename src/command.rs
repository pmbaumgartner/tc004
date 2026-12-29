//! Run a system command, checking its status before using any output.

use anyhow::{Context, Result, bail};
use tokio::process::Command;

pub async fn run(program: &str, arguments: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("could not run {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn refuses_partial_output_on_failure() {
    assert!(
        run("/bin/sh", &["-c", "echo partial; exit 1"])
            .await
            .is_err()
    );
}
