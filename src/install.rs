//! Write Canopa to a disk: an ESP, and a Btrfs volume that is encrypted unless
//! the answers say otherwise.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use rustix::thread::{UnshareFlags, unshare_unsafe};

use crate::{
    answers::Answers,
    command::Runner,
    disks::Disk,
    medium::{Medium, REPOSITORIES},
    report::{Logged, Reporter, Step},
    secure_boot,
};

/// The top level of the target's Btrfs volume.
pub(crate) const VOLUME: &str = "/run/canopa-install/volume";
pub(crate) const ESP: &str = "/run/canopa-install/esp";
/// Device mapper name of the target's volume while this program uses it.
pub(crate) const MAPPER: &str = "canopa-install";
/// Canopa's regular users start here.
const USER_ID: &str = "1000";
const MOUNT_OPTIONS: &str = "noatime,compress=zstd";

pub(crate) fn install(
    medium: &Medium,
    answers: &Answers,
    disk: &Disk,
    report: &Reporter,
) -> Result<()> {
    let runner = Runner::logged()?;
    keep_mounts_private(&runner)?;

    let target = Target {
        medium,
        answers,
        runner: &runner,
        report,
        root: Path::new(VOLUME).join("@"),
    };
    let result = target.write(disk);
    let closed = close(&runner, &[REPOSITORIES, secure_boot::KEYS, ESP, VOLUME]);
    let installed = result.context(Logged)?;
    closed.context(Logged)?;
    report.done(&installed);
    Ok(())
}

/// What the person installing has to know at the end.
pub(crate) struct Installed {
    /// Unlocks an encrypted disk.
    pub(crate) recovery_key: Option<String>,
    /// Set if the system was set up for Secure Boot.
    pub(crate) secure_boot: Option<secure_boot::Keys>,
}

struct Target<'a> {
    medium: &'a Medium,
    answers: &'a Answers,
    runner: &'a Runner,
    report: &'a Reporter,
    /// The first boot environment.
    root: PathBuf,
}

impl Target<'_> {
    fn write(&self, disk: &Disk) -> Result<Installed> {
        let (esp, partition) = self.partition(disk)?;
        let mut kernel_options = format!("rd.vconsole.keymap={} rw", self.answers.keymap);
        let (device, recovery_key) = match &self.answers.passphrase {
            Some(passphrase) => {
                self.report.step(Step::Encrypt);
                let recovery_key = self.encrypt(&partition, passphrase)?;
                let uuid = self
                    .runner
                    .output(Command::new("cryptsetup").arg("luksUUID").arg(&partition))?;
                kernel_options.insert_str(
                    0,
                    &format!("rd.luks.name={uuid}=root rd.luks.options=discard "),
                );
                (Path::new("/dev/mapper").join(MAPPER), Some(recovery_key))
            }
            None => (partition, None),
        };
        if !self.answers.kernel_options.is_empty() {
            write!(kernel_options, " {}", self.answers.kernel_options)?;
        }
        self.format(&device, &esp)?;
        self.install_packages()?;
        self.configure(&device, &esp, &kernel_options)?;
        let secure_boot = self.install_boot_loader(&kernel_options)?;
        Ok(Installed {
            recovery_key,
            secure_boot,
        })
    }

    /// Create the ESP and the system partition, and return them in that order.
    fn partition(&self, disk: &Disk) -> Result<(PathBuf, PathBuf)> {
        self.report.step(Step::Partition);
        self.runner.run_with_input(
            Command::new("sfdisk")
                .args(["--wipe", "always", "--wipe-partitions", "always"])
                .arg(&disk.path),
            "label: gpt\n\
             size=1GiB, type=uefi, name=esp\n\
             type=4f68bce3-e8cd-4db1-96e7-fbcaf984b709, name=canopa\n",
        )?;
        // Another disk may have partitions of the same names, but not these IDs.
        let partition = |number: &str| -> Result<PathBuf> {
            let id = self.runner.output(
                Command::new("sfdisk")
                    .arg("--part-uuid")
                    .args([&disk.path, number]),
            )?;
            let path = Path::new("/dev/disk/by-partuuid").join(id.to_ascii_lowercase());
            self.runner.run(
                Command::new("udevadm")
                    .args(["wait", "--settle", "--timeout=30"])
                    .arg(&path),
            )?;
            Ok(path)
        };
        Ok((partition("1")?, partition("2")?))
    }

    /// Encrypt and open the partition, and return its recovery key.
    fn encrypt(&self, partition: &Path, passphrase: &str) -> Result<String> {
        self.runner.run_with_input(
            Command::new("cryptsetup")
                .args(["luksFormat", "--batch-mode", "--type=luks2", "--key-file=-"])
                .arg(partition),
            passphrase,
        )?;
        self.runner.run_with_input(
            Command::new("cryptsetup")
                .args(["open", "--allow-discards", "--key-file=-"])
                .arg(partition)
                .arg(MAPPER),
            passphrase,
        )?;
        let key = self.runner.output_with_input(
            Command::new("systemd-cryptenroll")
                .args(["--unlock-key-file=/dev/stdin", "--recovery-key"])
                .arg(partition),
            passphrase,
        )?;
        ensure!(!key.is_empty(), "systemd-cryptenroll printed no key");
        Ok(key)
    }

    fn format(&self, device: &Path, esp: &Path) -> Result<()> {
        self.report.step(Step::Format);
        self.runner.run(
            Command::new("mkfs.fat")
                .args(["-F", "32", "-n", "ESP"])
                .arg(esp),
        )?;
        self.runner.run(
            Command::new("mkfs.btrfs")
                .args(["--force", "--label", "canopa"])
                .arg(device),
        )?;
        mount_subvolume(self.runner, device, Path::new(VOLUME), "subvolid=5")?;
        for subvolume in ["@", "@environments", "@var", "@home"] {
            self.runner.run(
                Command::new("btrfs")
                    .args(["subvolume", "create"])
                    .arg(Path::new(VOLUME).join(subvolume)),
            )?;
        }
        // systemd creates it at the first boot, but CPS builds UKIs in it, which
        // `canopa-install enter` may need before that.
        self.runner.run(
            Command::new("install")
                .args(["-d", "-m", "1777"])
                .arg(Path::new(VOLUME).join("@var/tmp")),
        )?;
        mount_esp(self.runner, esp, Path::new(ESP))
    }

    fn install_packages(&self) -> Result<()> {
        self.report.step(Step::InstallPackages);
        self.cps(|cps| {
            cps.args(["image", "create", "--root"])
                .arg(&self.root)
                .arg("--config")
                .arg(self.medium.config())
                .arg("--bundle")
                .arg(self.medium.bundle())
        })?;
        // The initramfs triggers of some packages read it.
        self.write_file(
            "etc/vconsole.conf",
            &format!("KEYMAP={}\n", self.answers.keymap),
        )?;
        self.cps(|cps| {
            cps.args(["install", "--yes", "--root"])
                .arg(&self.root)
                .arg("--lock")
                .arg(self.medium.lock())
        })?;
        self.cps(|cps| cps.args(["verify", "--root"]).arg(&self.root))
    }

    fn configure(&self, device: &Path, esp: &Path, kernel_options: &str) -> Result<()> {
        self.report.step(Step::Configure);
        for directory in ["cps", "efi"] {
            create_dir_all(&self.root.join(directory))?;
        }
        let uuid = |device: &Path| {
            self.runner.output(
                Command::new("blkid")
                    .args(["--match-tag", "UUID", "--output", "value"])
                    .arg(device),
            )
        };
        self.write_file("etc/fstab", &fstab(&uuid(device)?, &uuid(esp)?))?;
        self.runner.run(
            Command::new("systemd-firstboot")
                .arg(format!("--root={}", self.root.display()))
                .arg(format!("--locale={}", self.answers.locale))
                .arg(format!("--timezone={}", self.answers.timezone))
                .arg(format!("--hostname={}", self.answers.hostname))
                .arg("--setup-machine-id"),
        )?;
        // systemd applies presets at boot only while there is no machine ID.
        self.runner.run(
            Command::new("systemctl")
                .arg(format!("--root={}", self.root.display()))
                .args(["preset-all", "--preset-mode=enable-only"]),
        )?;
        self.add_user(device)?;
        self.configure_cps(kernel_options)
    }

    fn add_user(&self, device: &Path) -> Result<()> {
        let home = self.root.join("home");
        mount_subvolume(self.runner, device, &home, "subvol=/@home")?;
        let user = &self.answers.user;
        self.runner.run(
            Command::new("useradd")
                .arg("--prefix")
                .arg(&self.root)
                .args(["--create-home", "--user-group", "--uid", USER_ID])
                .args(["--key", "HOME_MODE=0700"])
                .args(["--groups", "wheel", "--shell", "/usr/bin/bash", user]),
        )?;
        self.runner.run_with_input(
            Command::new("chpasswd").arg("--prefix").arg(&self.root),
            &format!("{user}:{}\n", self.answers.password),
        )?;
        self.runner.run(Command::new("umount").arg(&home))
    }

    /// Point the installed system at its own copy of the medium's catalogs.
    /// Payloads stay behind: what they hold is installed already.
    fn configure_cps(&self, kernel_options: &str) -> Result<()> {
        self.write_file(
            "etc/cps/image.kdl",
            &self
                .medium
                .installed_config(kernel_options, self.answers.secure_boot),
        )?;
        let repositories = Path::new(VOLUME)
            .join("@var")
            .join(REPOSITORIES.trim_start_matches("/var/"));
        create_dir_all(&repositories)?;
        for publisher in &self.medium.publishers {
            let keys = self.root.join("etc/cps/keys");
            create_dir_all(&keys)?;
            fs::copy(
                &publisher.trust_root,
                keys.join(format!("{}.trust.json", publisher.name)),
            )?;
            copy_catalog(&publisher.repository, &repositories.join(&publisher.name))
                .with_context(|| format!("copying the catalog of {}", publisher.name))?;
        }
        // CPS reads the catalogs at the path that it records.
        create_dir_all(Path::new(REPOSITORIES))?;
        self.runner.run(
            Command::new("mount")
                .arg("--bind")
                .arg(&repositories)
                .arg(REPOSITORIES),
        )?;
        self.cps(|cps| {
            cps.args(["publisher", "set-repository", "--root"])
                .arg(&self.root);
            for publisher in &self.medium.publishers {
                let name = &publisher.name;
                cps.arg("--repo")
                    .arg(format!("{name}={REPOSITORIES}/{name}"));
            }
            cps
        })?;
        self.runner.run(Command::new("umount").arg(REPOSITORIES))
    }

    fn install_boot_loader(&self, kernel_options: &str) -> Result<Option<secure_boot::Keys>> {
        self.report.step(Step::InstallBootLoader);
        self.runner.run(
            Command::new("bootctl")
                .arg(format!("--esp-path={ESP}"))
                .arg("install"),
        )?;
        if self.answers.secure_boot {
            secure_boot::create_keys(self.runner)?;
            secure_boot::sign_boot_loader(self.runner)?;
        }
        self.cps(|cps| {
            cps.args(["boot", "activate", "--known-good", "--root"])
                .arg(&self.root)
                .args(["--btrfs-volume", VOLUME, "--esp", ESP])
                .args(["--options", kernel_options]);
            if self.answers.secure_boot {
                cps.arg("--uki");
            }
            cps
        })?;
        // Last, so that the firmware never expects keys of a system that isn't there.
        self.answers
            .secure_boot
            .then(|| secure_boot::enroll_keys(self.runner))
            .transpose()
    }

    fn cps(&self, arguments: impl FnOnce(&mut Command) -> &mut Command) -> Result<()> {
        self.runner.run(arguments(&mut Command::new("cps")))
    }

    /// Write a file below the installed root.
    fn write_file(&self, path: &str, content: &str) -> Result<()> {
        let path = self.root.join(path);
        if let Some(directory) = path.parent() {
            create_dir_all(directory)?;
        }
        fs::write(&path, content).with_context(|| format!("writing {}", path.display()))
    }
}

/// Mounts made after this are not seen elsewhere and end with this process.
pub(crate) fn keep_mounts_private(runner: &Runner) -> Result<()> {
    // SAFETY: this process has one thread, so no other one depends on them.
    unsafe { unshare_unsafe(UnshareFlags::NEWNS) }.context("creating a mount namespace")?;
    runner.run(Command::new("mount").args(["--make-rprivate", "/"]))
}

/// Mount the subvolume of `device` that `option` names at a new directory.
pub(crate) fn mount_subvolume(
    runner: &Runner,
    device: &Path,
    at: &Path,
    option: &str,
) -> Result<()> {
    create_dir_all(at)?;
    runner.run(
        Command::new("mount")
            .args(["-t", "btrfs", "-o", &format!("{MOUNT_OPTIONS},{option}")])
            .arg(device)
            .arg(at),
    )
}

pub(crate) fn mount_esp(runner: &Runner, esp: &Path, at: &Path) -> Result<()> {
    create_dir_all(at)?;
    runner.run(
        Command::new("mount")
            .args(["-t", "vfat", "-o", "umask=0077"])
            .arg(esp)
            .arg(at),
    )
}

/// Unmount `mounts` and lock the volume, also after a failure, so that the disk is
/// free for another try.
pub(crate) fn close(runner: &Runner, mounts: &[&str]) -> Result<()> {
    for path in mounts {
        if is_mounted(path)? {
            runner.run(Command::new("umount").args(["--recursive", path]))?;
        }
    }
    if Path::new("/dev/mapper").join(MAPPER).exists() {
        runner.run(Command::new("cryptsetup").args(["close", MAPPER]))?;
    }
    Ok(())
}

fn is_mounted(path: &str) -> Result<bool> {
    let mounts = fs::read_to_string("/proc/self/mounts")?;
    Ok(mounts
        .lines()
        .any(|line| line.split(' ').nth(1) == Some(path)))
}

pub(crate) fn create_dir_all(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))
}

/// Close the volume of a run that was interrupted, which would keep its disk in
/// use. This fails harmlessly if that run still goes on.
pub(crate) fn close_interrupted() {
    if Path::new("/dev/mapper").join(MAPPER).exists() {
        let _ = Command::new("cryptsetup")
            .args(["close", MAPPER])
            .stderr(Stdio::null())
            .status();
    }
}

/// Copy a repository without its payloads, and name its one catalog as the
/// current one, which exported bundles leave out (kevinard/cps#167).
fn copy_catalog(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_file() {
            fs::copy(entry.path(), target)?;
            continue;
        }
        fs::create_dir(&target)?;
        if entry.file_name() == "blobs" {
            continue;
        }
        for object in fs::read_dir(entry.path())? {
            let object = object?;
            fs::copy(object.path(), target.join(object.file_name()))?;
        }
    }
    let current = to.join("current");
    if !current.exists() {
        let mut catalogs = fs::read_dir(to.join("catalogs"))?;
        let catalog = catalogs.next().context("it has no catalog")??;
        ensure!(catalogs.next().is_none(), "it has several catalogs");
        let mut digest = catalog.file_name().into_encoded_bytes();
        digest.push(b'\n');
        fs::write(current, digest)?;
    }
    Ok(())
}

/// The root has no `subvol=`: each boot entry selects its own.
fn fstab(volume: &str, esp: &str) -> String {
    format!(
        "UUID={volume} / btrfs {MOUNT_OPTIONS} 0 0\n\
         UUID={volume} /var btrfs {MOUNT_OPTIONS},subvol=/@var 0 0\n\
         UUID={volume} /home btrfs {MOUNT_OPTIONS},subvol=/@home 0 0\n\
         UUID={volume} /cps btrfs {MOUNT_OPTIONS},subvolid=5 0 0\n\
         UUID={esp} /efi vfat umask=0077 0 2\n"
    )
}
