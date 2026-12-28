//! Open a shell in the system installed on a disk, mounted as it is at boot.

use std::{
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;

use crate::{
    command::Runner,
    install::{
        ESP, MAPPER, VOLUME, close, create_dir_all, keep_mounts_private, mount_esp, mount_subvolume,
    },
    medium::{Medium, REPOSITORIES},
};

const ROOT: &str = "/run/canopa-install/root";
/// What CPS leaves in a system to have cps-finalize-trial.service run at shutdown.
const FINALIZE_FLAG: &str = "run/cps/finalize-trial";
/// GPT partition types.
const ESP_TYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const ROOT_TYPE: &str = "4f68bce3-e8cd-4db1-96e7-fbcaf984b709";

/// Run `command`, or a shell, in the system on `disk`, and return its status.
/// `subvolume` names the root to use instead of the one that boots next.
pub(crate) fn enter(
    disk: &Path,
    subvolume: Option<&str>,
    medium: Option<&Medium>,
    command: &[OsString],
) -> Result<ExitStatus> {
    let runner = Runner::terminal();
    let partitions = Partitions::find(&runner, disk)?;
    keep_mounts_private(&runner)?;
    let result = partitions
        .open(&runner, subvolume)
        .and_then(|()| mount_system(&runner, medium))
        .and_then(|()| run(disk, command));
    if Path::new(ROOT).join(FINALIZE_FLAG).exists() {
        finalize_trial();
    }
    let closed = close(&runner, &[ROOT, ESP, VOLUME]);
    let status = result?;
    closed.context("the disk is still in use")?;
    Ok(status)
}

struct Partitions {
    esp: Option<PathBuf>,
    root: PathBuf,
    encrypted: bool,
}

#[derive(Deserialize)]
struct Lsblk {
    blockdevices: Vec<Device>,
}

/// A row of `lsblk --json --list`.
#[derive(Deserialize)]
struct Device {
    path: PathBuf,
    parttype: Option<String>,
    fstype: Option<String>,
}

impl Partitions {
    fn find(runner: &Runner, disk: &Path) -> Result<Self> {
        let output = runner.output(
            Command::new("lsblk")
                .args(["--json", "--list", "--output", "PATH,PARTTYPE,FSTYPE"])
                .arg(disk),
        )?;
        let devices: Lsblk = serde_json::from_str(&output).context("reading lsblk output")?;
        Self::choose(devices.blockdevices)
            .with_context(|| format!("{} has no Canopa system on it", disk.display()))
    }

    fn choose(mut devices: Vec<Device>) -> Option<Self> {
        let mut take = |kind: &str| {
            let found = devices
                .iter()
                .position(|device| device.parttype.as_deref() == Some(kind))?;
            Some(devices.swap_remove(found))
        };
        let root = take(ROOT_TYPE)?;
        let encrypted = match root.fstype.as_deref() {
            Some("crypto_LUKS") => true,
            Some("btrfs") => false,
            _ => return None,
        };
        Some(Self {
            esp: take(ESP_TYPE).map(|esp| esp.path),
            root: root.path,
            encrypted,
        })
    }

    /// Unlock the volume, and mount the subvolumes and the ESP below [`ROOT`].
    fn open(&self, runner: &Runner, subvolume: Option<&str>) -> Result<()> {
        let device = if self.encrypted {
            unlock(&self.root)?;
            &Path::new("/dev/mapper").join(MAPPER)
        } else {
            &self.root
        };
        mount_subvolume(runner, device, Path::new(VOLUME), "subvolid=5")?;
        let option = match subvolume {
            Some(path) => {
                let path = path.trim_start_matches('/');
                let found = Path::new(VOLUME).join(path).join("usr").is_dir();
                ensure!(found, "there is no system in {path}; {}", choices());
                format!("subvol=/{path}")
            }
            None => self.next_root(runner).map_err(|error| {
                anyhow!(
                    "cannot tell which system boots next, {error:#}; {}",
                    choices()
                )
            })?,
        };
        let root = Path::new(ROOT);
        mount_subvolume(runner, device, root, &option)?;
        for (subvolume, directory) in [("@var", "var"), ("@home", "home")] {
            if Path::new(VOLUME).join(subvolume).exists() {
                let option = format!("subvol=/{subvolume}");
                mount_subvolume(runner, device, &root.join(directory), &option)?;
            }
        }
        mount_subvolume(runner, device, &root.join("cps"), "subvolid=5")?;
        // A damaged ESP is a reason to be here.
        if let Some(esp) = &self.esp
            && let Err(error) = mount_esp(runner, esp, &root.join("efi"))
        {
            eprintln!("Warning: /efi is not mounted: {error:#}");
        }
        Ok(())
    }

    /// The mount option for the root that the next boot starts.
    fn next_root(&self, runner: &Runner) -> Result<String> {
        #[derive(Deserialize)]
        struct Environment {
            id: String,
            is_default: bool,
        }
        let esp = self.esp.as_deref();
        let esp = esp.context("the disk has no EFI system partition")?;
        mount_esp(runner, esp, Path::new(ESP))?;
        let output =
            runner.output(Command::new("cps").args(["boot", "list", "--json", "--esp", ESP]))?;
        let environments: Vec<Environment> =
            serde_json::from_str(&output).context("reading the boot environments")?;
        let next = environments
            .into_iter()
            .find(|environment| environment.is_default)
            .context("no boot environment is selected")?;
        for entry in fs::read_dir(Path::new(ESP).join("loader/entries"))? {
            let entry = entry?;
            if entry.file_name().to_str().and_then(entry_id) == Some(&next.id) {
                let id = subvolume_id(&fs::read_to_string(entry.path())?)
                    .with_context(|| format!("{} names no subvolume", next.id))?;
                return Ok(format!("subvolid={id}"));
            }
        }
        bail!("{} has no boot entry", next.id)
    }
}

/// The boot environment of an entry file: `ID.conf`, or `ID+LEFT-DONE.conf` for a
/// trial. CPS documents both formats under "EFI System Partition state".
fn entry_id(file_name: &str) -> Option<&str> {
    file_name.strip_suffix(".conf")?.split('+').next()
}

fn subvolume_id(entry: &str) -> Option<u64> {
    let id = entry
        .lines()
        .find_map(|line| line.strip_prefix("# cps-btrfs-subvolid "))?;
    id.trim().parse().ok()
}

/// The roots on the volume, to choose from.
fn choices() -> String {
    let volume = Path::new(VOLUME);
    let staged = fs::read_dir(volume.join("@environments"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| format!("@environments/{}/root", entry.file_name().display()));
    let mut roots: Vec<_> = ["@".to_owned()]
        .into_iter()
        .chain(staged)
        .filter(|root| volume.join(root).join("usr").is_dir())
        .collect();
    roots.sort();
    format!("choose one with --subvolume:\n  {}", roots.join("\n  "))
}

/// cryptsetup asks for the passphrase itself, or reads it from standard input
/// when that is not a terminal.
fn unlock(partition: &Path) -> Result<()> {
    let status = Command::new("cryptsetup")
        .args(["open", "--allow-discards"])
        .arg(partition)
        .arg(MAPPER)
        .status()
        .context("running cryptsetup")?;
    ensure!(status.success(), "{} was not unlocked", partition.display());
    Ok(())
}

/// Give the system in [`ROOT`] what a running one has. Its `/run` is its own, so
/// that nothing in it can reach the live system's services.
fn mount_system(runner: &Runner, medium: Option<&Medium>) -> Result<()> {
    let root = Path::new(ROOT);
    let mount = |arguments: &[&str], from: &Path, at: &str| {
        runner.run(
            Command::new("mount")
                .args(arguments)
                .arg(from)
                .arg(root.join(at)),
        )
    };
    for tree in ["dev", "sys"] {
        mount(&["--rbind"], &Path::new("/").join(tree), tree)?;
    }
    let tmpfs = Path::new("tmpfs");
    mount(
        &["-t", "tmpfs", "-o", "mode=0755,nosuid,nodev"],
        tmpfs,
        "run",
    )?;
    mount(
        &["-t", "tmpfs", "-o", "mode=1777,nosuid,nodev"],
        tmpfs,
        "tmp",
    )?;
    // What is known about the disks, and name resolution.
    for shared in ["run/udev", "run/systemd/resolve"] {
        let live = Path::new("/").join(shared);
        if live.exists() {
            create_dir_all(&root.join(shared))?;
            mount(&["--bind"], &live, shared)?;
        }
    }
    // Without a mirror, whose cache has .tuf, the system has only the catalog of its
    // packages. Lend it the medium's, below its own: CPS takes one mount per
    // repository.
    for publisher in medium.iter().flat_map(|medium| &medium.publishers) {
        let path = format!("{REPOSITORIES}/{}", publisher.name);
        let path = path.trim_start_matches('/');
        let installed = root.join(path);
        if installed.join("catalogs").is_dir() && !installed.join(".tuf").exists() {
            let layers = format!(
                "lowerdir={}:{}",
                installed.display(),
                publisher.repository.display()
            );
            mount(
                &["-t", "overlay", "-o", &layers],
                Path::new("overlay"),
                path,
            )?;
        }
    }
    Ok(())
}

fn run(disk: &Path, command: &[OsString]) -> Result<ExitStatus> {
    let mut inside = if command.is_empty() {
        println!(
            "\nThis is the system on {}. Type exit to leave it and lock the disk.\n",
            disk.display()
        );
        let mut shell = in_system("/usr/bin/bash");
        shell.arg("--login");
        shell
    } else {
        let mut inside = in_system(&command[0]);
        inside.args(&command[1..]);
        inside
    };
    inside.status().context("running unshare")
}

/// Do what a shutdown does after a change that was staged for the next boot: bring
/// it the edits made to `/etc` since.
fn finalize_trial() {
    let status = in_system("cps").args(["boot", "finalize-trial"]).status();
    if !status.is_ok_and(|status| status.success()) {
        eprintln!("Warning: the next boot may not have the last changes to /etc");
    }
}

/// A command in the system. Everything it starts ends with it, since it is the first
/// process of a PID namespace.
fn in_system(program: impl AsRef<OsStr>) -> Command {
    let mut unshare = Command::new("unshare");
    unshare
        .args(["--pid", "--fork", "--kill-child", "--mount-proc"])
        .args(["--root", ROOT, "--"])
        .arg(program)
        .env("HOME", "/root")
        .env("SHELL", "/usr/bin/bash")
        // systemctl only changes files, instead of looking for a running systemd.
        .env("SYSTEMD_IN_CHROOT", "1");
    unshare
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boot_entry_names_its_environment_and_root() {
        for file in ["cps-1-4.conf", "cps-1-4+2.conf", "cps-1-4+0-2.conf"] {
            assert_eq!(entry_id(file), Some("cps-1-4"));
        }
        assert_eq!(entry_id("cps-1-4.cps-destroy"), None);
        let entry = "title Canopa\n# cps-btrfs-subvolid 277\n# cps-btrfs-path @\n";
        assert_eq!(subvolume_id(entry), Some(277));
        assert_eq!(subvolume_id("title Arch Linux\n"), None);
    }

    #[test]
    fn the_system_is_found_by_its_partition_types() {
        let choose = |fstype: &str| {
            Partitions::choose(
                serde_json::from_str(&format!(
                    r#"[{{"path": "/dev/sda", "parttype": null, "fstype": null}},
                        {{"path": "/dev/sda1", "parttype": "{ESP_TYPE}", "fstype": "vfat"}},
                        {{"path": "/dev/sda2", "parttype": "{ROOT_TYPE}", "fstype": "{fstype}"}}]"#
                ))
                .unwrap(),
            )
        };
        let found = choose("crypto_LUKS").unwrap();
        assert_eq!(found.root, Path::new("/dev/sda2"));
        assert_eq!(found.esp.as_deref(), Some(Path::new("/dev/sda1")));
        assert!(found.encrypted);
        assert!(!choose("btrfs").unwrap().encrypted);
        assert!(choose("ext4").is_none(), "another distribution");
    }
}
