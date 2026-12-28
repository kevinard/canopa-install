//! Progress for people, or as JSON lines for the graphical installer.

use std::{cell::OnceCell, time::Instant};

use anyhow::Error;
use serde::Serialize;

use crate::{command::LOG, disks::Disk};

/// Steps of an installation, in order.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Step {
    Partition,
    Encrypt,
    Format,
    InstallPackages,
    Configure,
    InstallBootLoader,
}

impl Step {
    fn title(self) -> &'static str {
        match self {
            Self::Partition => "Partitioning the disk",
            Self::Encrypt => "Encrypting the disk",
            Self::Format => "Creating the file systems",
            Self::InstallPackages => "Installing the packages (this takes several minutes)",
            Self::Configure => "Configuring the system",
            Self::InstallBootLoader => "Installing the boot loader",
        }
    }
}

#[derive(Serialize)]
#[serde(
    tag = "event",
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case"
)]
enum Event<'a> {
    Checked {
        disk: &'a Disk,
    },
    Step {
        step: Step,
    },
    Done {
        recovery_key: Option<&'a str>,
    },
    Error {
        message: String,
        log: Option<&'a str>,
    },
}

pub(crate) struct Reporter {
    json: bool,
    /// When the first step began.
    start: OnceCell<Instant>,
}

/// The installation failed after it began, so the log explains it.
#[derive(Debug)]
pub(crate) struct Logged;

impl std::fmt::Display for Logged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the installation failed")
    }
}

impl Reporter {
    pub(crate) fn new(json: bool) -> Self {
        Self {
            json,
            start: OnceCell::new(),
        }
    }

    pub(crate) fn checked(&self, disk: &Disk) {
        if self.json {
            emit(&Event::Checked { disk });
        } else {
            println!("The answers are valid. Installing would erase {disk}.");
        }
    }

    pub(crate) fn step(&self, step: Step) {
        if self.json {
            emit(&Event::Step { step });
        } else {
            let elapsed = self.start.get_or_init(Instant::now).elapsed().as_secs();
            println!("[{:2}:{:02}] {}", elapsed / 60, elapsed % 60, step.title());
        }
    }

    pub(crate) fn done(&self, recovery_key: Option<&str>) {
        if self.json {
            emit(&Event::Done { recovery_key });
            return;
        }
        println!("\nCanopa is installed.");
        if let Some(key) = recovery_key {
            println!(
                "\nThis recovery key unlocks the disk if you forget the passphrase.\n\
                 Write it down now, it is not shown again:\n\n    {key}"
            );
        }
        println!("\nRemove the installation medium and restart with: systemctl reboot");
    }

    pub(crate) fn error(&self, error: &Error) {
        let log = error.is::<Logged>().then_some(LOG);
        if self.json {
            emit(&Event::Error {
                message: format!("{error:#}"),
                log,
            });
            return;
        }
        eprintln!("canopa-install: {error:#}");
        if let Some(log) = log {
            eprintln!("The output of every command is in {log}.");
        }
    }
}

fn emit(event: &Event<'_>) {
    println!(
        "{}",
        serde_json::to_string(event).expect("events have string keys")
    );
}
