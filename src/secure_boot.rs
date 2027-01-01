//! Secure Boot with keys that belong to the installed system.
//!
//! The firmware starts systemd-boot, which starts the unified kernel images (UKIs)
//! that CPS builds. Both are signed with `sbctl`'s keys on the target's `/var`,
//! which every boot environment shares.

use std::{fs, io::ErrorKind, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::{
    command::Runner,
    install::{ESP, VOLUME, create_dir_all},
    medium::Medium,
};

/// Where `sbctl` and CPS look for the keys.
pub(crate) const KEYS: &str = "/var/lib/sbctl";
const SETUP_MODE: &str = "/sys/firmware/efi/efivars/SetupMode-8be4df61-93ca-11d2-aa0d-00e098032b8c";
/// Signs UKIs on the installed system.
const PACKAGE: &str = "apps/sbctl";
/// Creates the keys on the live system.
const TOOL: &str = "/usr/bin/sbctl";

/// Whether the firmware has the keys of the installed system.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Keys {
    Enrolled,
    NotEnrolled,
}

pub(crate) fn supported(medium: &Medium) -> Result<bool> {
    Ok(medium.installs(PACKAGE)? && Path::new(TOOL).exists())
}

pub(crate) fn check(medium: &Medium) -> Result<()> {
    ensure!(
        supported(medium)?,
        "this medium can't set up Secure Boot: it has to install {PACKAGE}, and have {TOOL} itself"
    );
    Ok(())
}

/// Create the target's keys, and keep them mounted at [`KEYS`] for `sbctl` and CPS.
pub(crate) fn create_keys(runner: &Runner) -> Result<()> {
    let keys = Path::new(VOLUME)
        .join("@var")
        .join(KEYS.trim_start_matches("/var/"));
    create_dir_all(&keys)?;
    create_dir_all(Path::new(KEYS))?;
    runner.run(Command::new("mount").arg("--bind").arg(&keys).arg(KEYS))?;
    runner.run(Command::new("sbctl").arg("create-keys"))
}

/// Sign systemd-boot, which `bootctl` installs at two places.
pub(crate) fn sign_boot_loader(runner: &Runner) -> Result<()> {
    for loader in ["EFI/systemd/systemd-bootx64.efi", "EFI/BOOT/BOOTX64.EFI"] {
        runner.run(
            Command::new("sbctl")
                .env("SYSTEMD_ESP_PATH", ESP)
                .arg("sign")
                .arg(Path::new(ESP).join(loader)),
        )?;
    }
    Ok(())
}

/// Give the firmware the keys if it accepts them. The system starts without them as
/// long as Secure Boot is off, so a failure is not one of the installation.
pub(crate) fn enroll_keys(runner: &Runner) -> Result<Keys> {
    // Microsoft's certificates stay allowed: the firmware of some graphics and
    // network cards is signed with them, and the machine may not start without it.
    let enrolled = in_setup_mode()?
        && runner
            .run(Command::new("sbctl").args(["enroll-keys", "--microsoft"]))
            .is_ok();
    Ok(if enrolled {
        Keys::Enrolled
    } else {
        Keys::NotEnrolled
    })
}

/// Whether the firmware has no owner yet and takes any keys.
fn in_setup_mode() -> Result<bool> {
    match fs::read(SETUP_MODE) {
        // Four bytes of attributes come before the value.
        Ok(variable) => Ok(variable.get(4) == Some(&1)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("reading the firmware's setup mode"),
    }
}
