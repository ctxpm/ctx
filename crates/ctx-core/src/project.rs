//! `ctx.toml`: which packages a directory wants and where they are installed.
//!
//! ```toml
//! [registries]
//! acme = "https://registry.acme.example"   # other registries this project takes packages from
//!
//! [packages]
//! team-handbook = "^1.0.0"                  # from the default registry
//! house-style = { version = "^2.0.0", registry = "acme" }
//!
//! [install]
//! dir = ".ctx/packages"          # where packages land, relative to this file
//! preserve = [".local", "*.local.yml"]   # paths inside a package kept across updates
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Context, Result, err};
use crate::manifest::is_package_name;
use crate::range;

pub const PROJECT_FILE: &str = "ctx.toml";
pub const DEFAULT_INSTALL_DIR: &str = ".ctx/packages";

fn default_dir() -> String {
    DEFAULT_INSTALL_DIR.to_string()
}

fn is_default_install(install: &Install) -> bool {
    install.dir == DEFAULT_INSTALL_DIR && install.preserve.is_empty()
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Install {
    #[serde(default = "default_dir")]
    pub dir: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserve: Vec<String>,
}

impl Default for Install {
    fn default() -> Self {
        Install {
            dir: default_dir(),
            preserve: Vec::new(),
        }
    }
}

/// What a project asks of one package: a range, and optionally the registry it comes from.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Wanted {
    /// `name = "^1.0.0"`: from the default registry.
    Range(String),
    /// `name = { version = "^1.0.0", registry = "acme" }`.
    Detailed {
        version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registry: Option<String>,
    },
}

impl Wanted {
    pub fn new(range: impl Into<String>, registry: Option<&str>) -> Wanted {
        match registry {
            Some(registry) => Wanted::Detailed {
                version: range.into(),
                registry: Some(registry.to_string()),
            },
            None => Wanted::Range(range.into()),
        }
    }

    pub fn range(&self) -> &str {
        match self {
            Wanted::Range(range) => range,
            Wanted::Detailed { version, .. } => version,
        }
    }

    /// Name of the entry in `[registries]` this package is bound to, if any.
    pub fn registry(&self) -> Option<&str> {
        match self {
            Wanted::Range(_) => None,
            Wanted::Detailed { registry, .. } => registry.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Project {
    /// Registries this project takes packages from, by a name of its own choosing. The
    /// value is the address of the registry, or the path of a descriptor file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub registries: BTreeMap<String, String>,
    #[serde(default)]
    pub packages: BTreeMap<String, Wanted>,
    #[serde(default, skip_serializing_if = "is_default_install")]
    pub install: Install,
}

/// A name for a registry: lower-case letters, digits and "-", starting with a letter or digit.
pub fn is_registry_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A relative path made of plain names only: no "..", no root, no drive.
fn is_contained(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

impl Project {
    /// Reads `ctx.toml` from a directory; a missing file is an empty project.
    pub fn load(dir: &Path) -> Result<Project> {
        let path = dir.join(PROJECT_FILE);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Project::default());
            }
            Err(error) => return Err(err(format!("cannot read {}: {error}", path.display()))),
        };
        let project: Project =
            toml::from_str(&raw).context(format!("cannot read {}", path.display()))?;
        project.validate().context(path.display())?;
        Ok(project)
    }

    pub fn validate(&self) -> Result<()> {
        for (name, source) in &self.registries {
            if !is_registry_name(name) {
                return Err(err(format!(
                    "\"{name}\" is not a valid registry name; use lower-case letters, digits and \"-\""
                )));
            }
            if source.trim().is_empty() {
                return Err(err(format!("registry \"{name}\" has no address")));
            }
        }
        for (name, wanted) in &self.packages {
            if !is_package_name(name) {
                return Err(err(format!("\"{name}\" is not a valid package name")));
            }
            range::parse(wanted.range())?;
            if let Some(registry) = wanted.registry() {
                if !self.registries.contains_key(registry) {
                    return Err(err(format!(
                        "\"{name}\" names the registry \"{registry}\", which [registries] does not list"
                    )));
                }
            }
        }
        if !is_contained(&self.install.dir) {
            return Err(err(
                "install.dir must be a relative path inside the project, without \"..\"",
            ));
        }
        for pattern in &self.install.preserve {
            if !is_contained(pattern) {
                return Err(err(format!(
                    "install.preserve entry \"{pattern}\" must be a relative path without \"..\""
                )));
            }
        }
        Ok(())
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let path = dir.join(PROJECT_FILE);
        let contents = toml::to_string_pretty(self).context("cannot serialise ctx.toml")?;
        fs::write(&path, contents).context(format!("cannot write {}", path.display()))
    }

    /// The ranges of the packages, for the resolver.
    pub fn ranges(&self) -> BTreeMap<String, String> {
        self.packages
            .iter()
            .map(|(name, wanted)| (name.clone(), wanted.range().to_string()))
            .collect()
    }

    /// Sets the range of a package and keeps the registry it was bound to.
    pub fn set_range(&mut self, name: &str, range: impl Into<String>) {
        let registry = self
            .packages
            .get(name)
            .and_then(|wanted| wanted.registry().map(str::to_string));
        self.packages
            .insert(name.to_string(), Wanted::new(range, registry.as_deref()));
    }

    /// Absolute directory packages are installed into.
    pub fn packages_dir(&self, project_dir: &Path) -> PathBuf {
        project_dir.join(&self.install.dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_an_empty_project_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::load(dir.path()).unwrap();
        assert!(project.packages.is_empty());
        assert_eq!(project.install.dir, ".ctx/packages");
        assert_eq!(
            project.packages_dir(dir.path()),
            dir.path().join(".ctx/packages")
        );
    }

    #[test]
    fn round_trips_and_omits_default_install_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = Project::default();
        project.set_range("team-handbook", "^1.0.0");
        project.save(dir.path()).unwrap();
        let written = fs::read_to_string(dir.path().join(PROJECT_FILE)).unwrap();
        assert!(written.contains("team-handbook = \"^1.0.0\""));
        assert!(!written.contains("[install]"));
        assert_eq!(Project::load(dir.path()).unwrap(), project);
    }

    #[test]
    fn reads_install_settings() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(PROJECT_FILE),
            "[packages]\nbase = \"*\"\n\n[install]\ndir = \"layers\"\npreserve = [\".local\", \"*.local.yml\", \"knowledge/.git\"]\n",
        )
        .unwrap();
        let project = Project::load(dir.path()).unwrap();
        assert_eq!(project.install.dir, "layers");
        assert_eq!(project.install.preserve.len(), 3);
        project.save(dir.path()).unwrap();
        assert_eq!(Project::load(dir.path()).unwrap(), project);
    }

    #[test]
    fn reads_and_writes_packages_bound_to_a_registry() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(PROJECT_FILE),
            "[registries]\nacme = \"https://registry.acme.example\"\n\n[packages]\nteam-handbook = \"^1.0.0\"\nhouse-style = { version = \"^2.0.0\", registry = \"acme\" }\n",
        )
        .unwrap();
        let mut project = Project::load(dir.path()).unwrap();
        assert_eq!(project.packages["team-handbook"].registry(), None);
        assert_eq!(project.packages["house-style"].registry(), Some("acme"));
        assert_eq!(project.ranges()["house-style"], "^2.0.0");

        // A new range keeps the binding; the file reads back the same.
        project.set_range("house-style", "^2.1.0");
        assert_eq!(project.packages["house-style"].registry(), Some("acme"));
        project.save(dir.path()).unwrap();
        let written = fs::read_to_string(dir.path().join(PROJECT_FILE)).unwrap();
        assert!(written.contains("team-handbook = \"^1.0.0\""), "{written}");
        assert_eq!(Project::load(dir.path()).unwrap(), project);
    }

    #[test]
    fn rejects_paths_that_leave_the_project_and_bad_entries() {
        let dir = tempfile::tempdir().unwrap();
        for contents in [
            "[install]\ndir = \"../outside\"\n",
            "[install]\ndir = \"/etc\"\n",
            "[install]\npreserve = [\"../x\"]\n",
            "[packages]\n\"Bad Name\" = \"*\"\n",
            "[packages]\nbase = \"^1 || ^2\"\n",
            "[packages]\nbase = { version = \"*\", registry = \"nowhere\" }\n",
            "[registries]\n\"Bad Name\" = \"https://r.example.dev\"\n",
            "[registries]\nacme = \"\"\n",
            "not toml at all [",
        ] {
            fs::write(dir.path().join(PROJECT_FILE), contents).unwrap();
            assert!(Project::load(dir.path()).is_err(), "{contents}");
        }
    }
}
