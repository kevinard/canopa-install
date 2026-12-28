//! The disks of this machine, and which of them can be erased.

use std::{fmt, fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{Mode, OFlags, open},
    io::Errno,
};
use serde::{Deserialize, Serialize};

const MINIMUM_GIB: u64 = 16;

#[derive(Serialize)]
pub(crate) struct Disk {
    pub(crate) path: String,
    /// In bytes.
    pub(crate) size: u64,
    pub(crate) model: Option<String>,
    pub(crate) serial: Option<String>,
    /// Why Canopa can't be installed on it.
    pub(crate) problem: Option<String>,
}

impl fmt::Display for Disk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({:.1} GB", self.path, self.size as f64 / 1e9)?;
        for detail in [&self.model, &self.serial].into_iter().flatten() {
            write!(f, ", {detail}")?;
        }
        f.write_str(")")
    }
}

#[derive(Deserialize)]
struct Lsblk {
    blockdevices: Vec<Device>,
}

/// A row of `lsblk --json`.
#[derive(Deserialize)]
struct Device {
    path: String,
    size: u64,
    model: Option<String>,
    serial: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    ro: bool,
}

pub(crate) fn list() -> Result<Vec<Disk>> {
    let output = Command::new("lsblk")
        .args(["--json", "--bytes", "--nodeps"])
        .args(["--output", "PATH,SIZE,MODEL,SERIAL,TYPE,RO"])
        .output()
        .context("running lsblk")?;
    ensure!(output.status.success(), "lsblk failed ({})", output.status);
    let devices: Lsblk = serde_json::from_slice(&output.stdout).context("reading lsblk output")?;
    let text = |text: Option<String>| {
        text.map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };
    Ok(devices
        .blockdevices
        .into_iter()
        // lsblk calls compressed memory a disk too.
        .filter(|device| device.kind == "disk" && !device.path.starts_with("/dev/zram"))
        .map(|device| Disk {
            problem: problem(&device),
            path: device.path,
            size: device.size,
            model: text(device.model),
            serial: text(device.serial),
        })
        .collect())
}

/// Find a disk by any of its names, such as a link in `/dev/disk/by-id`.
pub(crate) fn find(path: &Path) -> Result<Disk> {
    let device = fs::canonicalize(path).with_context(|| format!("finding {}", path.display()))?;
    list()?
        .into_iter()
        .find(|disk| Path::new(&disk.path) == device)
        .with_context(|| format!("{} is not a whole disk", path.display()))
}

fn problem(device: &Device) -> Option<String> {
    if device.ro {
        return Some("it is read-only".to_owned());
    }
    if device.size < MINIMUM_GIB << 30 {
        return Some(format!("it is smaller than {MINIMUM_GIB} GiB"));
    }
    // The kernel refuses an exclusive open when the disk or one of its partitions
    // is mounted, used by LVM or LUKS, or is the medium this system runs from.
    match open(
        &device.path,
        OFlags::RDONLY | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(_) => None,
        Err(Errno::BUSY) => Some("it is in use".to_owned()),
        Err(error) => Some(error.to_string()),
    }
}
