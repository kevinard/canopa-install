//! Ask for the answers on a terminal.

use std::process::{Command, Stdio};

use anyhow::{Result, ensure};
use inquire::{Confirm, Password, PasswordDisplayMode, Select, Text, validator::Validation};

use crate::{
    answers::{self, Answers},
    disks::{self, Disk},
};

type Check = fn(&str) -> Result<()>;

/// Secure Boot is offered only if the medium supports it.
pub(crate) fn ask(secure_boot_supported: bool) -> Result<Answers> {
    println!("This installs Canopa on a whole disk. Nothing is written before you confirm.\n");
    let keymap = select("Keyboard layout", answers::keymaps()?, "us")?;
    // Passwords must be typed in the layout that the installed system will use.
    // This fails harmlessly over SSH or a serial line, which have no layout.
    let _ = Command::new("loadkeys")
        .arg(&keymap)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let locale = select("Language and region", answers::locales()?, "en_US.UTF-8")?;
    let timezone = select("Time zone", answers::timezones()?, "UTC")?;
    let hostname = text("Computer name", Some("canopa"), answers::check_hostname)?;
    let user = text("Your user name", None, answers::check_user)?;
    let password = new_password(&format!("password for {user}"))?;

    let disks: Vec<_> = disks::list()?
        .into_iter()
        .filter(|disk| disk.problem.is_none())
        .collect();
    ensure!(
        !disks.is_empty(),
        "no disk is free; see canopa-install disks"
    );
    let disk = Select::new("Disk to erase", disks).prompt()?;
    let encrypt = Confirm::new("Encrypt the disk?")
        .with_default(true)
        .prompt()?;
    let passphrase = encrypt
        .then(|| new_password("disk passphrase"))
        .transpose()?;
    let secure_boot = secure_boot_supported
        && Confirm::new("Set up Secure Boot with this system's own keys?")
            .with_default(false)
            .with_help_message("This blocks hibernation and kernel modules that Canopa didn't sign")
            .prompt()?;

    Ok(Answers {
        disk: disk.path.into(),
        passphrase,
        keymap,
        locale,
        timezone,
        hostname,
        user,
        password,
        kernel_options: String::new(),
        secure_boot,
    })
}

/// Ask to type the disk's name, since erasing the wrong one can't be undone.
pub(crate) fn confirm(disk: &Disk) -> Result<()> {
    println!("\nThis erases everything on {disk}.");
    let typed = Text::new(&format!("Type {} to install:", disk.path)).prompt()?;
    ensure!(
        typed.trim() == disk.path,
        "not confirmed; nothing was changed"
    );
    Ok(())
}

/// Ask for a new password twice.
pub(crate) fn new_password(what: &str) -> Result<String> {
    Ok(Password::new(&format!("New {what}:"))
        .with_display_mode(PasswordDisplayMode::Masked)
        .with_custom_confirmation_message("Again:")
        .with_custom_confirmation_error_message("They differ.")
        .with_validator(validator(answers::check_password))
        .prompt()?)
}

fn select(question: &str, options: Vec<String>, default: &str) -> Result<String> {
    let default = options.iter().position(|option| option == default);
    Ok(Select::new(question, options)
        .with_starting_cursor(default.unwrap_or(0))
        .with_help_message("Type to filter, arrows to move, Enter to select")
        .prompt()?)
}

fn text(question: &str, default: Option<&str>, check: Check) -> Result<String> {
    let mut prompt = Text::new(question).with_validator(validator(check));
    prompt.default = default;
    Ok(prompt.prompt()?)
}

fn validator(
    check: Check,
) -> impl Fn(&str) -> Result<Validation, inquire::CustomUserError> + Clone {
    move |input: &str| {
        Ok(match check(input) {
            Ok(()) => Validation::Valid,
            Err(error) => Validation::Invalid(error.into()),
        })
    }
}
