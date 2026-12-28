//! Run the system's tools.

use std::{
    ffi::OsStr,
    fs::File,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};

pub(crate) const LOG: &str = "/run/canopa-install.log";

pub(crate) struct Runner {
    /// Where the output of commands goes, or `None` for the terminal.
    log: Option<File>,
}

impl Runner {
    /// Write the commands and their output to [`LOG`], not to the screen.
    pub(crate) fn logged() -> Result<Self> {
        let log = File::create(LOG).with_context(|| format!("creating {LOG}"))?;
        Ok(Self { log: Some(log) })
    }

    pub(crate) fn terminal() -> Self {
        Self { log: None }
    }

    fn sink(&self) -> Result<Stdio> {
        Ok(match &self.log {
            Some(log) => log.try_clone()?.into(),
            None => Stdio::inherit(),
        })
    }

    pub(crate) fn run(&self, command: &mut Command) -> Result<()> {
        self.start(command.stdout(self.sink()?), None).map(drop)
    }

    /// Run a command that reads `input`, which is not logged.
    pub(crate) fn run_with_input(&self, command: &mut Command, input: &str) -> Result<()> {
        self.start(command.stdout(self.sink()?), Some(input))
            .map(drop)
    }

    /// Run a command and return its trimmed output, which is not logged.
    pub(crate) fn output(&self, command: &mut Command) -> Result<String> {
        self.output_with_input(command, "")
    }

    pub(crate) fn output_with_input(&self, command: &mut Command, input: &str) -> Result<String> {
        let output = self.start(command.stdout(Stdio::piped()), Some(input))?;
        Ok(String::from_utf8(output)?.trim().to_owned())
    }

    fn start(&self, command: &mut Command, input: Option<&str>) -> Result<Vec<u8>> {
        let program = Path::new(command.get_program())
            .file_name()
            .unwrap_or(OsStr::new("command"))
            .to_string_lossy()
            .into_owned();
        if let Some(mut log) = self.log.as_ref() {
            writeln!(log, "+ {command:?}")?;
        }
        let mut child = command
            .env("LC_ALL", "C.UTF-8")
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(self.sink()?)
            .spawn()
            .with_context(|| format!("running {program}"))?;
        if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
            stdin
                .write_all(input.as_bytes())
                .with_context(|| format!("writing to {program}"))?;
        }
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "{program} failed ({})",
            output.status
        );
        Ok(output.stdout)
    }
}
