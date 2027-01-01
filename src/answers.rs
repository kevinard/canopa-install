//! What the person installing decides, read from KDL or asked by [`crate::guided`].

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use kdl::{KdlDocument, KdlNode, KdlValue};

/// Holds secrets, so it has no `Debug`.
pub(crate) struct Answers {
    pub(crate) disk: PathBuf,
    /// LUKS2 passphrase, or `None` for an unencrypted system.
    pub(crate) passphrase: Option<String>,
    pub(crate) keymap: String,
    pub(crate) locale: String,
    pub(crate) timezone: String,
    pub(crate) hostname: String,
    /// The first user, who administers the system through `wheel`.
    pub(crate) user: String,
    pub(crate) password: String,
    /// More kernel arguments for the installed system.
    pub(crate) kernel_options: String,
    /// Sign what the system boots with keys of its own.
    pub(crate) secure_boot: bool,
}

impl Answers {
    /// Parse an answers file. `secret` supplies the passwords that it leaves out.
    /// Encryption must be turned off explicitly.
    pub(crate) fn parse(
        text: &str,
        mut secret: impl FnMut(&str) -> Result<String>,
    ) -> Result<Self> {
        let doc = KdlDocument::parse_v2(text).map_err(|error| {
            // Quote no source text: it may hold a password.
            let details = error.diagnostics.iter().find_map(|d| d.message.as_deref());
            anyhow!("invalid KDL: {}", details.unwrap_or("syntax error"))
        })?;
        let mut nodes = Nodes(doc.nodes().iter().collect());

        let header = nodes.take("schema-version")?.context("no schema-version")?;
        ensure!(
            header.get(0).and_then(KdlValue::as_integer) == Some(1)
                && property(header, "kind")? == Some("install-answers"),
            "expected schema-version 1 kind=\"install-answers\""
        );
        let disk = nodes.string("disk")?.into();
        let keymap = nodes.string("keymap")?;
        let locale = nodes.string("locale")?;
        let timezone = nodes.string("timezone")?;
        let hostname = nodes.string("hostname")?;
        let kernel_options = match nodes.take("kernel-options")? {
            Some(node) => argument(node)?,
            None => String::new(),
        };
        let secure_boot = match nodes.take("secure-boot")? {
            Some(node) => switch(node)?,
            None => false,
        };
        let user = nodes.take("user")?.context("no user")?;
        let user_name = argument(user)?;
        let password = property(user, "password")?.map(str::to_owned);
        let encryption = nodes.take("encryption")?;
        let encrypted = match encryption {
            Some(node) if node.get(0).is_some() => switch(node)?,
            _ => true,
        };
        let passphrase = match encryption {
            Some(node) => property(node, "passphrase")?.map(str::to_owned),
            None => None,
        };
        ensure!(
            encrypted || passphrase.is_none(),
            "encryption is off but has a passphrase"
        );
        if let Some(node) = nodes.0.first() {
            bail!("unknown or repeated setting {}", node.name().value());
        }

        Ok(Self {
            disk,
            passphrase: match passphrase {
                None if encrypted => Some(secret("disk passphrase")?),
                passphrase => passphrase,
            },
            keymap,
            locale,
            timezone,
            hostname,
            password: match password {
                Some(password) => password,
                None => secret(&format!("password for {user_name}"))?,
            },
            user: user_name,
            kernel_options,
            secure_boot,
        })
    }

    /// Check the answers against the live system, which has the same packages as
    /// the installed one will.
    pub(crate) fn check(&self) -> Result<()> {
        check_keymap(&self.keymap)?;
        check_locale(&self.locale)?;
        check_timezone(&self.timezone)?;
        check_hostname(&self.hostname)?;
        check_user(&self.user)?;
        check_password(&self.password).context("user password")?;
        if let Some(passphrase) = &self.passphrase {
            check_password(passphrase).context("disk passphrase")?;
        }
        ensure!(
            !self.kernel_options.contains(char::is_control),
            "kernel-options must be a single line"
        );
        Ok(())
    }
}

/// Nodes not read yet, so that what is left over is an error.
struct Nodes<'a>(Vec<&'a KdlNode>);

impl<'a> Nodes<'a> {
    fn take(&mut self, name: &str) -> Result<Option<&'a KdlNode>> {
        let Some(index) = self.0.iter().position(|node| node.name().value() == name) else {
            return Ok(None);
        };
        let node = self.0.remove(index);
        let properties: &[&str] = match name {
            "schema-version" => &["kind"],
            "encryption" => &["passphrase"],
            "user" => &["password"],
            _ => &[],
        };
        let mut arguments = 0;
        for entry in node.entries() {
            match entry.name() {
                None => arguments += 1,
                Some(key) => ensure!(
                    properties.contains(&key.value()),
                    "unknown property {} of {name}",
                    key.value()
                ),
            }
        }
        ensure!(
            arguments <= 1 && node.children().is_none(),
            "{name} takes one value"
        );
        Ok(Some(node))
    }

    fn string(&mut self, name: &str) -> Result<String> {
        argument(self.take(name)?.with_context(|| format!("no {name}"))?)
    }
}

fn argument(node: &KdlNode) -> Result<String> {
    let value = node.get(0).and_then(KdlValue::as_string);
    let value = value.with_context(|| format!("{} takes a string", node.name().value()))?;
    Ok(value.to_owned())
}

fn switch(node: &KdlNode) -> Result<bool> {
    let value = node.get(0).and_then(KdlValue::as_bool);
    value.with_context(|| format!("{} takes #true or #false", node.name().value()))
}

fn property<'a>(node: &'a KdlNode, key: &str) -> Result<Option<&'a str>> {
    node.get(key)
        .map(|value| {
            value
                .as_string()
                .with_context(|| format!("{key} takes a string"))
        })
        .transpose()
}

pub(crate) fn check_keymap(keymap: &str) -> Result<()> {
    ensure!(
        keymaps()?.iter().any(|known| known == keymap),
        "unknown keymap {keymap:?}; see localectl list-keymaps"
    );
    Ok(())
}

fn check_locale(locale: &str) -> Result<()> {
    ensure!(
        locales()?.iter().any(|known| known == locale),
        "unknown locale {locale:?}; see localectl list-locales"
    );
    Ok(())
}

fn check_timezone(timezone: &str) -> Result<()> {
    ensure!(
        timezones()?.iter().any(|known| known == timezone),
        "unknown time zone {timezone:?}; use a name such as Europe/Paris"
    );
    Ok(())
}

pub(crate) fn check_hostname(hostname: &str) -> Result<()> {
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    ensure!(
        hostname.len() <= 64 && hostname.split('.').all(label),
        "a hostname has letters, digits and inner hyphens"
    );
    Ok(())
}

pub(crate) fn check_user(user: &str) -> Result<()> {
    ensure!(
        user.len() <= 32
            && user.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && user
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'),
        "a user name has lowercase letters, digits, - and _, and starts with a letter"
    );
    for file in ["/etc/passwd", "/etc/group"] {
        let accounts = fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
        ensure!(
            !accounts
                .lines()
                .any(|line| line.split(':').next() == Some(user)),
            "{user} is a system account"
        );
    }
    Ok(())
}

pub(crate) fn check_password(password: &str) -> Result<()> {
    ensure!(!password.is_empty(), "it is empty");
    ensure!(
        !password.contains(char::is_control),
        "it has a control character"
    );
    Ok(())
}

pub(crate) fn keymaps() -> Result<Vec<String>> {
    localectl("list-keymaps")
}

pub(crate) fn locales() -> Result<Vec<String>> {
    localectl("list-locales")
}

fn localectl(verb: &str) -> Result<Vec<String>> {
    let output = Command::new("localectl")
        .args(["--no-pager", verb])
        .output()
        .context("running localectl")?;
    ensure!(output.status.success(), "localectl {verb} failed");
    let names = String::from_utf8(output.stdout)?;
    Ok(names.lines().map(str::to_owned).collect())
}

/// `UTC` and the zones of `zone1970.tab`, whose third column is the name.
pub(crate) fn timezones() -> Result<Vec<String>> {
    let table = Path::new("/usr/share/zoneinfo/zone1970.tab");
    let table = fs::read_to_string(table).context("reading the time zones")?;
    let mut zones: Vec<_> = table
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split('\t').nth(2))
        .map(str::to_owned)
        .collect();
    zones.push("UTC".to_owned());
    zones.sort_unstable();
    Ok(zones)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWERS: &str = r#"
        schema-version 1 kind="install-answers"
        disk "/dev/nvme0n1"
        keymap "fr"
        locale "fr_FR.UTF-8"
        timezone "Europe/Paris"
        hostname "canopa"
        user "ada" password="p1"
    "#;

    fn no_secret(what: &str) -> Result<String> {
        bail!("asked for the {what}")
    }

    fn parse_error(text: &str) -> String {
        match Answers::parse(text, no_secret) {
            Ok(_) => panic!("accepted {text}"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[test]
    fn encryption_is_on_unless_turned_off() -> Result<()> {
        assert_eq!(parse_error(ANSWERS), "asked for the disk passphrase");
        let asked = Answers::parse(ANSWERS, |_| Ok("typed".to_owned()))?;
        assert_eq!(asked.passphrase.as_deref(), Some("typed"));
        assert_eq!(asked.password, "p1");
        let given = format!("{ANSWERS}\nencryption passphrase=\"p2\"");
        let given = Answers::parse(&given, no_secret)?;
        assert_eq!(given.passphrase.as_deref(), Some("p2"));
        let off = Answers::parse(&format!("{ANSWERS}\nencryption #false"), no_secret)?;
        assert_eq!(off.passphrase, None);
        Ok(())
    }

    #[test]
    fn secure_boot_is_off_unless_asked_for() -> Result<()> {
        let text = format!("{ANSWERS}\nencryption #false");
        assert!(!Answers::parse(&text, no_secret)?.secure_boot);
        let on = Answers::parse(&format!("{text}\nsecure-boot #true"), no_secret)?;
        assert!(on.secure_boot);
        assert_eq!(
            parse_error(&format!("{text}\nsecure-boot")),
            "secure-boot takes #true or #false"
        );
        Ok(())
    }

    #[test]
    fn mistakes_are_refused_without_quoting_secrets() {
        for (addition, message) in [
            ("dsk \"/dev/sda\"", "unknown or repeated setting dsk"),
            (
                "disk \"/dev/sda\"\nencryption #false",
                "unknown or repeated setting disk",
            ),
            (
                "encryption #false passphrase=\"p2\"",
                "encryption is off but has a passphrase",
            ),
            (
                "encryption pasphrase=\"p2\"",
                "unknown property pasphrase of encryption",
            ),
        ] {
            assert_eq!(parse_error(&format!("{ANSWERS}\n{addition}")), message);
        }
        let error = parse_error("user \"ada\" password=\"hunter2");
        assert!(error.starts_with("invalid KDL") && !error.contains("hunter2"));
    }

    #[test]
    fn names_are_checked() {
        for name in ["canopa", "node-1.example.org", "A1"] {
            assert!(check_hostname(name).is_ok(), "{name}");
        }
        for name in ["", "-a", "a-", "a..b", "a b", "é", &"a".repeat(64)] {
            assert!(check_hostname(name).is_err(), "{name}");
        }
        for name in ["", "Ada", "1ada", "root", "a:b", &"a".repeat(33)] {
            assert!(check_user(name).is_err(), "{name}");
        }
    }
}
