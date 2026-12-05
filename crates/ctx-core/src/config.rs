//! Per-user state: which registries are known and the sign-in session for each.
//!
//! Lives in `$CTX_CONFIG_DIR`, else `$XDG_CONFIG_HOME/ctx`, else `~/.config/ctx`
//! (`%APPDATA%\ctx` on Windows).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::descriptor::Descriptor;
use crate::error::{Context, Result, err};

const CONFIG_FILE: &str = "config.json";
const CREDENTIALS_FILE: &str = "credentials.json";

/// A registry the user added with `ctx registry add`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RegistryEntry {
    /// Where the descriptor came from: a URL or a file path.
    pub source: String,
    pub descriptor: Descriptor,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_registry: Option<String>,
    #[serde(default)]
    pub registries: BTreeMap<String, RegistryEntry>,
    /// Set when the user removed the registry that is built into this binary, so that it
    /// is not added again.
    #[serde(default, skip_serializing_if = "is_false")]
    pub builtin_disabled: bool,
    /// Names of registries that only exist for the running command: one that was given by
    /// its address without ever being added. Never written to disk, and never signed in to.
    #[serde(skip)]
    pub transient: BTreeSet<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Name under which the registry built into a release binary is added.
pub const BUILTIN_NAME: &str = "public";

fn is_url(source: &str) -> bool {
    source.starts_with("https://") || source.starts_with("http://")
}

/// One spelling for the address of a registry, so that two ways of writing the same
/// address (a trailing slash, a symlinked path) are recognised as one registry.
pub fn normalise_source(source: &str) -> String {
    let source = source.trim();
    if is_url(source) {
        return source.trim_end_matches('/').to_string();
    }
    fs::canonicalize(source)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| source.to_string())
}

pub fn same_source(a: &str, b: &str) -> bool {
    normalise_source(a) == normalise_source(b)
}

/// A signed-in session for one registry.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Session {
    pub email: String,
    pub refresh_token: String,
    pub id_token: String,
    /// Unix time in seconds at which `id_token` expires.
    pub expires_at: u64,
}

pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("CTX_CONFIG_DIR").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(dir).join("ctx"));
    }
    if cfg!(windows) {
        if let Some(dir) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(dir).join("ctx"));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| err("cannot find your home directory; set CTX_CONFIG_DIR"))?;
    Ok(PathBuf::from(home).join(".config").join("ctx"))
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).context(format!("cannot read {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(err(format!("cannot read {}: {error}", path.display()))),
    }
}

/// Writes a file so that it is never seen half-written, readable by the owner only.
fn write_private(path: &Path, contents: &str) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| err("config path has no parent directory"))?;
    fs::create_dir_all(dir).context(format!("cannot create {}", dir.display()))?;
    let temporary = path.with_extension("tmp");
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        let mut file = options
            .open(&temporary)
            .context(format!("cannot write {}", temporary.display()))?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&temporary, path).context(format!("cannot write {}", path.display()))?;
    Ok(())
}

impl Config {
    pub fn load() -> Result<Config> {
        read_json(&config_dir()?.join(CONFIG_FILE))
    }

    pub fn save(&self) -> Result<()> {
        write_private(
            &config_dir()?.join(CONFIG_FILE),
            &serde_json::to_string_pretty(&self.lasting())?,
        )
    }

    /// The configuration without what only exists for the running command.
    fn lasting(&self) -> Config {
        let mut lasting = self.clone();
        lasting
            .registries
            .retain(|name, _| !self.transient.contains(name));
        if lasting
            .default_registry
            .as_ref()
            .is_some_and(|name| self.transient.contains(name))
        {
            lasting.default_registry = None;
        }
        lasting
    }

    /// Whether a registry was only added for the running command.
    pub fn is_transient(&self, name: &str) -> bool {
        self.transient.contains(name)
    }

    /// Adds a registry for the running command only, under its address as its name.
    pub fn add_transient(&mut self, source: &str, descriptor: Descriptor) -> String {
        let name = normalise_source(source);
        self.registries.insert(
            name.clone(),
            RegistryEntry {
                source: name.clone(),
                descriptor,
            },
        );
        self.transient.insert(name.clone());
        name
    }

    /// The registry to use: the one named or addressed, else the default, else the only one.
    pub fn registry(&self, name: Option<&str>) -> Result<(String, &RegistryEntry)> {
        let name = match name.or(self.default_registry.as_deref()) {
            Some(name) => name.to_string(),
            None if self.registries.len() == 1 => {
                self.registries.keys().next().cloned().unwrap_or_default()
            }
            None if self.registries.is_empty() => {
                return Err(err(
                    "no registry configured; add one with `ctx registry add <url>`",
                ));
            }
            None => {
                return Err(err(
                    "several registries are configured; pick one with --registry or `ctx registry use`",
                ));
            }
        };
        // A name the user gave a registry, or else the address of one that was added.
        if let Some(entry) = self.registries.get(&name) {
            return Ok((name, entry));
        }
        let (name, entry) = self.by_source(&name).ok_or_else(|| {
            err(format!(
                "unknown registry \"{name}\"; see `ctx registry list`"
            ))
        })?;
        Ok((name.clone(), entry))
    }
}

impl Config {
    /// The configured registry with this address, if there is one.
    pub fn by_source(&self, source: &str) -> Option<(&String, &RegistryEntry)> {
        let wanted = normalise_source(source);
        self.registries
            .iter()
            .find(|(_, entry)| normalise_source(&entry.source) == wanted)
    }

    /// Makes sure the registry built into this binary is listed, unless the user removed
    /// it. `fetch` reads its descriptor and is only called when the entry is missing.
    /// Returns whether the configuration changed.
    pub fn ensure_builtin(
        &mut self,
        url: &str,
        fetch: impl FnOnce(&str) -> Result<Descriptor>,
    ) -> Result<bool> {
        if self.builtin_disabled
            || self.by_source(url).is_some()
            || self.registries.contains_key(BUILTIN_NAME)
        {
            return Ok(false);
        }
        let descriptor = fetch(url)?;
        self.registries.insert(
            BUILTIN_NAME.to_string(),
            RegistryEntry {
                source: url.to_string(),
                descriptor,
            },
        );
        if self.default_registry.is_none() {
            self.default_registry = Some(BUILTIN_NAME.to_string());
        }
        Ok(true)
    }
}

/// Sign-in sessions, keyed by registry name. Stored in a file only the owner can read.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Credentials {
    #[serde(default)]
    pub sessions: BTreeMap<String, Session>,
}

impl Credentials {
    pub fn load() -> Result<Credentials> {
        read_json(&config_dir()?.join(CREDENTIALS_FILE))
    }

    pub fn save(&self) -> Result<()> {
        write_private(
            &config_dir()?.join(CREDENTIALS_FILE),
            &serde_json::to_string_pretty(self)?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLIC: &str = "https://registry.example.dev";

    fn descriptor(_: &str) -> Result<Descriptor> {
        Descriptor::parse(
            r#"{"schemaVersion":1,"firebase":{"projectId":"p","apiKey":"k","storageBucket":"b"},"api":"https://registry.example.dev/v1"}"#,
        )
    }

    fn entry(source: &str) -> RegistryEntry {
        RegistryEntry {
            source: source.to_string(),
            descriptor: descriptor("").unwrap(),
        }
    }

    #[test]
    fn adds_the_builtin_registry_next_to_others_and_only_once() {
        let mut config = Config::default();
        config
            .registries
            .insert("acme".into(), entry("https://registry.acme.example"));
        config.default_registry = Some("acme".into());

        assert!(config.ensure_builtin(PUBLIC, descriptor).unwrap());
        assert_eq!(config.registries[BUILTIN_NAME].source, PUBLIC);
        assert_eq!(
            config.default_registry.as_deref(),
            Some("acme"),
            "a default the user chose stays"
        );
        let never = |_: &str| -> Result<Descriptor> { panic!("must not fetch again") };
        assert!(!config.ensure_builtin(PUBLIC, never).unwrap());
    }

    #[test]
    fn the_builtin_registry_becomes_the_default_when_there_is_none() {
        let mut config = Config::default();
        assert!(config.ensure_builtin(PUBLIC, descriptor).unwrap());
        assert_eq!(config.default_registry.as_deref(), Some(BUILTIN_NAME));
    }

    #[test]
    fn leaves_the_builtin_registry_out_when_it_is_known_or_was_removed() {
        let never = |_: &str| -> Result<Descriptor> { panic!("must not fetch") };

        // Added by an older version under another name, written with a trailing slash.
        let mut known = Config::default();
        known
            .registries
            .insert("default".into(), entry("https://registry.example.dev/"));
        assert!(!known.ensure_builtin(PUBLIC, never).unwrap());
        assert_eq!(known.by_source(PUBLIC).unwrap().0, "default");

        let mut removed = Config {
            builtin_disabled: true,
            ..Config::default()
        };
        assert!(!removed.ensure_builtin(PUBLIC, never).unwrap());
        assert!(removed.registries.is_empty());
    }

    #[test]
    fn finds_a_registry_by_name_or_by_address() {
        let mut config = Config::default();
        config
            .registries
            .insert("acme".into(), entry("https://registry.acme.example"));
        assert_eq!(config.registry(Some("acme")).unwrap().0, "acme");
        assert_eq!(
            config
                .registry(Some("https://registry.acme.example/"))
                .unwrap()
                .0,
            "acme"
        );
        assert!(config.registry(Some("https://elsewhere.example")).is_err());

        // One that was only given by its address is known for this command, not saved.
        let name = config.add_transient("https://elsewhere.example/", descriptor("").unwrap());
        assert_eq!(name, "https://elsewhere.example");
        assert!(config.is_transient(&name) && !config.is_transient("acme"));
        assert_eq!(
            config
                .registry(Some("https://elsewhere.example"))
                .unwrap()
                .0,
            name
        );
        let saved = serde_json::to_string(&config.lasting()).unwrap();
        assert!(
            saved.contains("registry.acme.example") && !saved.contains("elsewhere"),
            "{saved}"
        );
    }

    #[test]
    fn compares_addresses_without_minding_a_trailing_slash() {
        assert!(same_source(
            "https://r.example.dev/",
            "https://r.example.dev"
        ));
        assert!(!same_source(
            "https://r.example.dev",
            "https://other.example.dev"
        ));
    }
}
