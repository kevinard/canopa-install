//! Install Canopa from its live medium: `canopa-tools iso` puts a signed offline
//! bundle in `/install`, and this program writes it to a disk.

mod answers;
mod command;
mod disks;
mod enter;
mod guided;
mod install;
mod medium;
mod report;
mod secure_boot;

use std::{
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};

use crate::{answers::Answers, disks::Disk, medium::Medium, report::Reporter};

/// Install Canopa on a disk. Without a command, ask what to install
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Directory with the medium's bundle and image.kdl
    #[arg(long, value_name = "DIR", default_value = "/install", global = true)]
    medium: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List the disks and whether Canopa can be installed on them
    Disks {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Install from an answers file
    Apply(Apply),
    /// Open a shell in the system installed on a disk, to repair it
    Enter {
        /// The whole disk, such as /dev/nvme0n1
        disk: PathBuf,
        /// Use this root instead of the one that boots next, such as @
        #[arg(long, value_name = "PATH")]
        subvolume: Option<String>,
        /// Run this command instead of a shell
        #[arg(last = true)]
        command: Vec<OsString>,
    },
}

#[derive(Args)]
struct Apply {
    /// Answers in KDL, or - for standard input
    answers: PathBuf,
    /// Erase the disk without asking
    #[arg(short, long)]
    yes: bool,
    /// Check the answers and the disk, and change nothing
    #[arg(short = 'n', long, conflicts_with = "yes")]
    dry_run: bool,
    /// Print progress as one JSON object per line, and never ask anything
    #[arg(long)]
    json: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = matches!(&cli.command, Some(Command::Apply(apply)) if apply.json);
    let report = Reporter::new(json);
    match run(cli, &report) {
        Ok(code) => code,
        Err(error) => {
            report.error(&error);
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, report: &Reporter) -> Result<ExitCode> {
    ensure!(
        rustix::process::geteuid().is_root(),
        "canopa-install needs root to read and write disks"
    );
    match cli.command {
        Some(Command::Disks { json }) => list_disks(json)?,
        Some(Command::Enter {
            disk,
            subvolume,
            command,
        }) => {
            let medium = Medium::open(&cli.medium).ok();
            install::close_interrupted();
            let status = enter::enter(&disk, subvolume.as_deref(), medium.as_ref(), &command)?;
            let code = status.code().and_then(|code| u8::try_from(code).ok());
            return Ok(code.map_or(ExitCode::FAILURE, ExitCode::from));
        }
        Some(Command::Apply(apply)) => {
            let medium = Medium::open(&cli.medium)?;
            install::close_interrupted();
            let answers = read_answers(&apply)?;
            let disk = check(&answers, &medium)?;
            if apply.dry_run {
                report.checked(&disk);
                return Ok(ExitCode::SUCCESS);
            }
            if !apply.yes {
                ensure!(!apply.json, "--json needs --yes, since it cannot ask");
                guided::confirm(&disk)?;
            }
            install::install(&medium, &answers, &disk, report)?;
        }
        None => {
            let medium = Medium::open(&cli.medium)?;
            install::close_interrupted();
            let answers = guided::ask(secure_boot::supported(&medium)?)?;
            let disk = check(&answers, &medium)?;
            guided::confirm(&disk)?;
            install::install(&medium, &answers, &disk, report)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Everything that can be known before the disk is erased.
fn check(answers: &Answers, medium: &Medium) -> Result<Disk> {
    ensure!(
        Path::new("/sys/firmware/efi").exists(),
        "this system was started in BIOS mode; Canopa needs UEFI"
    );
    answers.check()?;
    if answers.secure_boot {
        secure_boot::check(medium)?;
    }
    let disk = disks::find(&answers.disk)?;
    if let Some(problem) = &disk.problem {
        bail!("cannot install on {disk}: {problem}");
    }
    Ok(disk)
}

fn read_answers(apply: &Apply) -> Result<Answers> {
    let text = if apply.answers == Path::new("-") {
        let mut text = String::new();
        io::stdin().read_to_string(&mut text).map(|_| text)
    } else {
        fs::read_to_string(&apply.answers)
    }
    .with_context(|| format!("reading {}", apply.answers.display()))?;
    Answers::parse(&text, |what| {
        ensure!(!apply.json, "the answers have no {what}");
        guided::new_password(what)
    })
    .with_context(|| format!("in {}", apply.answers.display()))
}

fn list_disks(json: bool) -> Result<()> {
    let disks = disks::list()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&disks)?);
        return Ok(());
    }
    for disk in disks {
        match &disk.problem {
            None => println!("{disk}"),
            Some(problem) => println!("{disk}: {problem}"),
        }
    }
    Ok(())
}
