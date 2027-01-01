//! The `/install` directory of a medium written by `canopa-tools iso`.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use kdl::{KdlDocument, KdlEntry, KdlNode, KdlValue};
use serde::{Deserialize, de::IgnoredAny};

/// Where the installed system caches its publishers' repositories.
pub(crate) const REPOSITORIES: &str = "/var/lib/cps";

pub(crate) struct Medium {
    dir: PathBuf,
    config: KdlDocument,
    pub(crate) publishers: Vec<Publisher>,
}

pub(crate) struct Publisher {
    pub(crate) name: String,
    pub(crate) repository: PathBuf,
    pub(crate) trust_root: PathBuf,
}

impl Medium {
    pub(crate) fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("image.kdl");
        let text = fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))
            .context("this is not a Canopa installation medium")?;
        let medium =
            Self::parse(dir, &text).with_context(|| format!("reading {}", path.display()))?;
        ensure!(medium.lock().exists(), "the medium has no image lock");
        Ok(medium)
    }

    fn parse(dir: &Path, text: &str) -> Result<Self> {
        let mut config =
            KdlDocument::parse_v2(text).map_err(|error| anyhow!("invalid KDL: {error:?}"))?;
        let mut publishers = Vec::new();
        for node in config.nodes_mut() {
            match node.name().value() {
                "schema-version" | "architecture" | "facet" => {}
                "publisher" => publishers.push(Publisher::relocate(dir, node)?),
                name => bail!("{name} is not supported on a medium"),
            }
        }
        ensure!(!publishers.is_empty(), "no publisher");
        Ok(Self {
            dir: dir.to_owned(),
            config,
            publishers,
        })
    }

    pub(crate) fn config(&self) -> PathBuf {
        self.dir.join("image.kdl")
    }

    pub(crate) fn bundle(&self) -> PathBuf {
        self.dir.join("bundle")
    }

    pub(crate) fn lock(&self) -> PathBuf {
        self.dir.join("bundle/image.lock.json")
    }

    /// Whether the medium installs `package`.
    pub(crate) fn installs(&self, package: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Lock {
            packages: BTreeMap<String, IgnoredAny>,
        }
        let path = self.lock();
        let lock: Lock = serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("reading {}", path.display()))?;
        Ok(lock.packages.contains_key(package))
    }

    /// The installed system's `/etc/cps/image.kdl`.
    pub(crate) fn installed_config(&self, kernel_options: &str, secure_boot: bool) -> String {
        let mut added = KdlDocument::new();
        let mut boot = KdlNode::new("boot-btrfs");
        for (key, value) in [
            ("volume", "/cps"),
            ("environments", "/cps/@environments"),
            ("esp", "/efi"),
            ("options", kernel_options),
        ] {
            boot.push(KdlEntry::new_prop(key, value));
        }
        if secure_boot {
            boot.push(KdlEntry::new_prop("uki", true));
        }
        added.nodes_mut().push(boot);
        for package in ["system/elf-runtime", "system/systemd"] {
            let mut stage = KdlNode::new("stage-package");
            stage.push(KdlEntry::new(package));
            added.nodes_mut().push(stage);
        }
        added.autoformat();
        format!("{}{added}", self.config)
    }
}

impl Publisher {
    /// Read a publisher and point its node at the installed system's paths.
    fn relocate(dir: &Path, node: &mut KdlNode) -> Result<Self> {
        let name = node.get(0).and_then(KdlValue::as_string);
        let name = name.context("a publisher has no name")?.to_owned();
        ensure!(
            !name.is_empty() && !name.starts_with('.') && !name.contains('/'),
            "bad publisher name {name:?}"
        );
        let children = node.children_mut().as_mut();
        let children = children.with_context(|| format!("publisher {name} is empty"))?;
        let mut replace = |key: &str, installed: String| -> Result<PathBuf> {
            let value = children
                .get_mut(key)
                .and_then(|node| node.entry_mut(0))
                .with_context(|| format!("publisher {name} has no {key}"))?;
            let path = value.value().as_string();
            // Paths are relative to the configuration's directory.
            let path = dir.join(path.with_context(|| format!("{key} takes a string"))?);
            *value = KdlEntry::new(installed);
            Ok(path)
        };
        Ok(Self {
            repository: replace("repository", format!("{REPOSITORIES}/{name}"))?,
            trust_root: replace("trust-root", format!("keys/{name}.trust.json"))?,
            name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_installed_config_names_the_installed_paths() -> Result<()> {
        let medium = Medium::parse(
            Path::new("/install"),
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
facet "debug.symbols" #false
publisher "canopa" track="2027" {
    repository "bundle/repositories/canopa"
    trust-root "canopa.trust.json"
}
"#,
        )?;
        let [publisher] = medium.publishers.as_slice() else {
            panic!("expected one publisher");
        };
        assert_eq!(
            (&*publisher.repository, &*publisher.trust_root),
            (
                Path::new("/install/bundle/repositories/canopa"),
                Path::new("/install/canopa.trust.json")
            )
        );
        assert_eq!(
            medium.installed_config("rw quiet", false),
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
facet "debug.symbols" #false
publisher "canopa" track="2027" {
    repository "/var/lib/cps/canopa"
    trust-root "keys/canopa.trust.json"
}
boot-btrfs volume="/cps" environments="/cps/@environments" esp="/efi" options="rw quiet"
stage-package "system/elf-runtime"
stage-package "system/systemd"
"#
        );
        let signed = medium.installed_config("rw quiet", true);
        assert!(signed.contains(
            "options=\"rw quiet\" uki=#true
"
        ));
        Ok(())
    }
}
