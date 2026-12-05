//! `ctx` — command-line front end of the ctx package manager.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use ctx_core::config::{
    BUILTIN_NAME, Config, Credentials, RegistryEntry, normalise_source, same_source,
};
use ctx_core::descriptor::{Descriptor, WELL_KNOWN_PATH};
use ctx_core::error::{Context, err};
use ctx_core::install::{self, Target};
use ctx_core::lockfile::{LOCKFILE_VERSION, LockedPackage, Lockfile};
use ctx_core::manifest::is_package_name;
use ctx_core::project::{Project, Wanted, is_registry_name};
use ctx_core::registry::{AccessInfo, Registry, TrustedPublisher, VersionInfo};
use ctx_core::reqwest::blocking::Client;
use ctx_core::resolve::{self, Options, Source};
use ctx_core::{Error, Result, archive, auth, range};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "ctx",
    version,
    about = "Package manager for context artifacts",
    propagate_version = true
)]
struct Cli {
    /// Registry to use instead of the default, by the name you gave it or by its address;
    /// with `install <package>`, the registry those packages come from
    #[arg(long, global = true, value_name = "NAME|ADDRESS")]
    registry: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the registries ctx knows about
    Registry {
        #[command(subcommand)]
        command: RegistryCommand,
    },
    /// Sign in to the registry with your Google account
    Login {
        /// Sign in to an emulated registry as this address (development only)
        #[arg(long, value_name = "EMAIL", hide = true)]
        dev_email: Option<String>,
    },
    /// Forget the sign-in session for the registry
    Logout,
    /// Show who is signed in
    Whoami,
    /// Install packages, or everything listed in ctx.toml
    Install(InstallArgs),
    /// Move installed packages to the newest versions their ranges allow
    Update {
        /// Packages to update; all when omitted
        packages: Vec<String>,
        #[command(flatten)]
        project: ProjectArgs,
    },
    /// Remove packages from this project
    Uninstall {
        #[arg(required = true)]
        packages: Vec<String>,
        #[command(flatten)]
        project: ProjectArgs,
    },
    /// List the packages installed in this project
    List {
        #[command(flatten)]
        project: ProjectArgs,
    },
    /// Show installed packages that have a newer version
    Outdated {
        #[command(flatten)]
        project: ProjectArgs,
    },
    /// Show a package and its versions, from every registry you added that has it
    Info {
        package: String,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// List the packages you can read in the registries you added, optionally filtered
    Search {
        query: Option<String>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Fetch one package from a registry without installing it: no project, no
    /// dependencies. For tools that place packages themselves
    Download {
        /// <name> or <name>@<version or range>
        spec: String,
        /// Directory to write <name>-<version>.tgz to
        #[arg(
            short,
            long,
            value_name = "DIR",
            default_value = ".",
            conflicts_with = "unpack"
        )]
        output: PathBuf,
        /// Unpack the package into this directory instead; it must be empty or not exist
        #[arg(long, value_name = "DIR")]
        unpack: Option<PathBuf>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Build a package archive from a directory
    Pack {
        dir: PathBuf,
        /// Where to write the archive (default: <name>-<version>.tgz)
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Publish a package directory or archive
    Publish {
        path: PathBuf,
        /// Publish under this dist-tag instead of moving "latest"
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
    },
    /// Claim a package name and set who can read it, before the first publish
    Create(CreateArgs),
    /// Mark a version as yanked, so ranges no longer select it
    Yank {
        /// name@version
        spec: String,
        /// Make the version selectable again
        #[arg(long)]
        undo: bool,
    },
    /// Show or change who can read and maintain a package
    Access {
        #[command(subcommand)]
        command: AccessCommand,
    },
}

#[derive(Subcommand)]
enum RegistryCommand {
    /// Add a registry by its address, or by the path of a descriptor file
    Add {
        source: String,
        /// Name to refer to this registry by
        #[arg(long)]
        name: Option<String>,
    },
    /// List configured registries
    List,
    /// Make a registry the default
    Use { name: String },
    /// Forget a registry and its sign-in session
    Remove { name: String },
}

#[derive(Subcommand)]
enum AccessCommand {
    /// Show the access lists of a package
    List { package: String },
    /// Give read access to email addresses or, written as @example.dev, to a whole domain
    Grant {
        package: String,
        #[arg(required = true)]
        who: Vec<String>,
        /// Make them maintainers instead of readers
        #[arg(long)]
        maintainer: bool,
    },
    /// Take access away again
    Revoke {
        package: String,
        #[arg(required = true)]
        who: Vec<String>,
        #[arg(long)]
        maintainer: bool,
    },
    /// Let the workflows of a GitHub repository publish this package without a personal login
    Trust {
        package: String,
        /// owner/repo
        repository: String,
        /// Only this workflow file, for example release.yml (or a full owner/repo/.github/workflows/file.yml)
        #[arg(long, value_name = "FILE")]
        workflow: Option<String>,
        /// Only jobs running on this git ref, for example refs/heads/main
        #[arg(long = "ref", value_name = "REF")]
        git_ref: Option<String>,
        /// Only jobs using this deployment environment
        #[arg(long, value_name = "NAME")]
        environment: Option<String>,
    },
    /// Stop trusting a GitHub repository
    Untrust {
        package: String,
        /// owner/repo
        repository: String,
    },
    /// Make a package public or restricted
    Visibility {
        package: String,
        #[arg(value_parser = ["public", "restricted"])]
        visibility: String,
    },
}

#[derive(Args)]
struct ProjectArgs {
    /// Project directory (default: the current directory)
    #[arg(long, value_name = "DIR", default_value = ".")]
    dir: PathBuf,
}

#[derive(Args)]
struct InstallArgs {
    /// Packages to add, as name or name@range
    packages: Vec<String>,
    #[command(flatten)]
    project: ProjectArgs,
    /// Fail when a dependency cannot be read instead of leaving it out
    #[arg(long)]
    strict: bool,
    /// Install exactly what ctx.lock says and change nothing
    #[arg(long)]
    frozen: bool,
}

#[derive(Args)]
struct CreateArgs {
    name: String,
    /// Kind of context, for example "project"
    #[arg(long = "type", value_name = "TYPE")]
    kind: String,
    #[arg(long, default_value = "")]
    description: String,
    /// Readable by anyone instead of only the people you grant access
    #[arg(long)]
    public: bool,
    /// Email address or @domain that may read the package (repeatable)
    #[arg(long = "reader", value_name = "WHO")]
    readers: Vec<String>,
    /// Email address of an additional maintainer (repeatable)
    #[arg(long = "maintainer", value_name = "EMAIL")]
    maintainers: Vec<String>,
    /// GitHub repository (owner/repo) whose workflows may publish (repeatable)
    #[arg(long = "trust", value_name = "OWNER/REPO")]
    trusted: Vec<String>,
}

fn http() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("ctx/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(120))
        .build()?)
}

fn environment(variable: &str) -> Option<String> {
    std::env::var(variable)
        .ok()
        .filter(|value| !value.is_empty())
}

/// The environment variable that carries a token for one registry, by its name.
fn token_variable(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("CTX_TOKEN_{name}")
}

/// Which token from the environment goes to a registry. `CTX_TOKEN` only ever goes to the
/// registry the command was pointed at, so that a project that also uses another registry
/// does not hand that one a token meant for the first.
fn environment_token(
    named: Option<String>,
    general: Option<String>,
    selected: bool,
) -> Option<String> {
    named.or(if selected { general } else { None })
}

/// The token to present to a registry: one from the environment (for CI), else the stored
/// session, refreshed when it is about to expire. `None` means anonymous.
///
/// `name` is the name the user gave the registry, `alias` the name the project gives it;
/// `selected` says whether this is the registry the command was pointed at.
fn token_for(
    http: &Client,
    name: Option<&str>,
    alias: Option<&str>,
    descriptor: &Descriptor,
    selected: bool,
) -> Result<Option<String>> {
    let named = [name, alias]
        .into_iter()
        .flatten()
        .find_map(|name| environment(&token_variable(name)));
    if let Some(token) = environment_token(named, environment("CTX_TOKEN"), selected) {
        return Ok(Some(token));
    }
    let Some(name) = name else {
        return Ok(None);
    };
    let mut credentials = Credentials::load()?;
    let Some(session) = credentials.sessions.get(name).cloned() else {
        return Ok(None);
    };
    if auth::is_fresh(&session) {
        return Ok(Some(session.id_token));
    }
    let refreshed = auth::refresh(http, descriptor, &session)?;
    let token = refreshed.id_token.clone();
    credentials.sessions.insert(name.to_string(), refreshed);
    credentials.save()?;
    Ok(Some(token))
}

/// Address of the registry built into release builds. It is always listed, under the name
/// "public", unless the user removed it.
const DEFAULT_REGISTRY: Option<&str> = option_env!("CTX_DEFAULT_REGISTRY");

fn builtin_registry() -> Option<&'static str> {
    DEFAULT_REGISTRY.filter(|url| !url.is_empty())
}

fn is_url(source: &str) -> bool {
    source.starts_with("https://") || source.starts_with("http://")
}

fn fetch_descriptor(source: &str) -> Result<Descriptor> {
    let raw = if is_url(source) {
        let url = if source.ends_with(".json") {
            source.to_string()
        } else {
            format!("{}{WELL_KNOWN_PATH}", source.trim_end_matches('/'))
        };
        let response = http()?.get(&url).send()?;
        if !response.status().is_success() {
            return Err(err(format!(
                "{url} returned {}; is this a ctx registry?",
                response.status()
            )));
        }
        response.text()?
    } else {
        fs::read_to_string(source).context(format!("cannot read {source}"))?
    };
    Descriptor::parse(&raw)
}

/// Loads the configuration and makes sure the built-in registry of a release build is in it.
fn load_config() -> Result<Config> {
    load_config_for(true)
}

/// `needs_registry` is false for commands that only manage the list of registries: those
/// must work on a machine that cannot reach the built-in one.
fn load_config_for(needs_registry: bool) -> Result<Config> {
    let mut config = Config::load()?;
    if let Some(url) = builtin_registry() {
        let alone = needs_registry && config.registries.is_empty();
        match config.ensure_builtin(url, fetch_descriptor) {
            Ok(true) => {
                eprintln!(
                    "Added the registry at {url} as \"{BUILTIN_NAME}\" (`ctx registry remove {BUILTIN_NAME}` takes it out)."
                );
                config.save()?;
            }
            Ok(false) => {}
            // Without any registry nothing works; with others, carry on with those.
            Err(error) if alone => return Err(error),
            Err(error) => eprintln!(
                "warning: cannot add the registry at {url}: {error} (`ctx registry remove {BUILTIN_NAME}` stops ctx from trying)"
            ),
        }
    }
    Ok(config)
}

/// Loads the configuration for a command that was pointed at a registry with `--registry`.
/// A registry may be given by its address without having been added: it is then known for
/// this command only and read without signing in, as a project file may name one too.
fn load_config_selecting(selected: Option<&str>) -> Result<Config> {
    let mut config = load_config()?;
    if let Some(selected) = selected {
        let known =
            config.registries.contains_key(selected) || config.by_source(selected).is_some();
        if !known && (is_url(selected) || Path::new(selected).is_file()) {
            let descriptor = fetch_descriptor(selected)?;
            config.add_transient(selected, descriptor);
        }
    }
    Ok(config)
}

/// The token for the registry a command was pointed at. A registry that was only given by
/// its address gets none, not even `CTX_TOKEN`: a secret goes to a registry the user
/// added, never to an address that merely appeared on a command line.
fn selected_token(
    http: &Client,
    config: &Config,
    name: &str,
    descriptor: &Descriptor,
) -> Result<Option<String>> {
    if config.is_transient(name) {
        return Ok(None);
    }
    token_for(http, Some(name), None, descriptor, true)
}

/// Refuses to sign in to, or out of, a registry that was only given by its address.
fn require_added(config: &Config, name: &str) -> Result<()> {
    if config.is_transient(name) {
        return Err(err(format!(
            "the registry at {name} is not one you added; run `ctx registry add {name}` first"
        )));
    }
    Ok(())
}

/// The one registry a command that does not look at a project works against.
fn open_registry(selected: Option<&str>) -> Result<Registry> {
    let config = load_config_selecting(selected)?;
    let (name, entry) = config.registry(selected)?;
    let http = http()?;
    let token = selected_token(&http, &config, &name, &entry.descriptor)?;
    Ok(Registry::new(http, entry.descriptor.clone(), token))
}

/// An address as a project file wrote it, with a relative file path taken from the
/// directory of that project.
fn absolute_source(project_dir: &Path, source: &str) -> String {
    if is_url(source) || Path::new(source).is_absolute() {
        source.to_string()
    } else {
        project_dir.join(source).to_string_lossy().into_owned()
    }
}

/// A registry that is in use by the running command.
struct Opened {
    registry: Registry,
    /// What to tell the user when something cannot be read here and nobody is signed in.
    hint: Option<String>,
}

/// The registries a project draws on: the default one, and the ones `ctx.toml` names. Each
/// is opened on first use, with its own sign-in.
struct Registries {
    config: Config,
    http: Client,
    /// `--registry`: stands in for the default registry.
    selected: Option<String>,
    /// The registry `CTX_TOKEN` is meant for, when that is not the default one: the one
    /// named with `--registry` while installing packages from it.
    token_for: Option<String>,
    project_dir: PathBuf,
    /// `[registries]` of the project: its name for a registry, and the address.
    aliases: BTreeMap<String, String>,
    /// By normalised address.
    opened: BTreeMap<String, Opened>,
}

impl Registries {
    fn new(selected: Option<&str>, project: &Project, dir: &Path) -> Result<Registries> {
        Ok(Registries {
            config: load_config_selecting(selected)?,
            http: http()?,
            selected: selected.map(str::to_string),
            token_for: None,
            project_dir: dir.to_path_buf(),
            aliases: project.registries.clone(),
            opened: BTreeMap::new(),
        })
    }

    /// An address as `ctx.toml` wrote it, with a relative file path made absolute.
    fn absolute(&self, source: &str) -> String {
        absolute_source(&self.project_dir, source)
    }

    /// Whether `CTX_TOKEN` goes to the registry at this normalised address.
    fn receives_general_token(&self, key: &str) -> bool {
        let recipient = match &self.token_for {
            Some(name) => self
                .config
                .registry(Some(name))
                .map(|(_, entry)| normalise_source(&entry.source)),
            None => self.default_source(),
        };
        recipient.is_ok_and(|recipient| recipient == key)
    }

    /// Normalised address of the registry for packages that name none.
    fn default_source(&self) -> Result<String> {
        let (_, entry) = self.config.registry(self.selected.as_deref())?;
        Ok(normalise_source(&entry.source))
    }

    /// The registries a command that only reads looks in: the one given with --registry,
    /// else every registry the user added, the default one first.
    fn all_sources(&self) -> Result<Vec<String>> {
        if self.selected.is_some() {
            return Ok(vec![self.default_source()?]);
        }
        if self.config.registries.is_empty() {
            // Says how to add one.
            self.config.registry(None)?;
        }
        let mut sources: Vec<String> = self.default_source().into_iter().collect();
        for entry in self.config.registries.values() {
            let source = normalise_source(&entry.source);
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        Ok(sources)
    }

    /// Normalised address of the registry the project binds a package to.
    fn source_of(&self, wanted: &Wanted) -> Result<String> {
        match wanted.registry() {
            Some(alias) => {
                let source = self.aliases.get(alias).ok_or_else(|| {
                    err(format!(
                        "ctx.toml does not list a registry \"{alias}\" under [registries]"
                    ))
                })?;
                Ok(normalise_source(&self.absolute(source)))
            }
            None => self.default_source(),
        }
    }

    /// The registry at an address; an empty address (a version 1 lockfile) is the default.
    fn open(&mut self, source: &str) -> Result<&Opened> {
        let key = if source.is_empty() {
            self.default_source()?
        } else {
            normalise_source(source)
        };
        if !self.opened.contains_key(&key) {
            let alias = self
                .aliases
                .iter()
                .find(|(_, source)| normalise_source(&self.absolute(source)) == key)
                .map(|(alias, _)| alias.clone());
            let selected = self.receives_general_token(&key);
            let added = self
                .config
                .by_source(&key)
                .filter(|(name, _)| !self.config.is_transient(name));
            let opened = match added {
                Some((name, entry)) => {
                    let token = token_for(
                        &self.http,
                        Some(name),
                        alias.as_deref(),
                        &entry.descriptor,
                        selected,
                    )?;
                    let hint = token.is_none().then(|| {
                        format!(
                            "you are not signed in to the registry \"{name}\"; run `ctx login --registry {name}`"
                        )
                    });
                    Opened {
                        registry: Registry::new(self.http.clone(), entry.descriptor.clone(), token),
                        hint,
                    }
                }
                None => {
                    // A registry the project names but the user never added: readable
                    // without signing in, which shows its public packages only.
                    let descriptor = match self.config.by_source(&key) {
                        Some((_, entry)) => entry.descriptor.clone(),
                        None => fetch_descriptor(&key)?,
                    };
                    // Never the general token: nobody chose this registry as its
                    // recipient by adding it. Only a token named after the project's
                    // own alias for it.
                    let token = token_for(&self.http, None, alias.as_deref(), &descriptor, false)?;
                    let name = alias.as_deref().unwrap_or("<name>");
                    let hint = token.is_none().then(|| {
                        format!(
                            "the registry at {key} is not one you added, so it was read without signing in; run `ctx registry add {key} --name {name}` and `ctx login --registry {name}`"
                        )
                    });
                    Opened {
                        registry: Registry::new(self.http.clone(), descriptor, token),
                        hint,
                    }
                }
            };
            self.opened.insert(key.clone(), opened);
        }
        Ok(&self.opened[&key])
    }

    /// Adds, to an error, what the user can do about registries that were read anonymously.
    fn explain(&self, error: Error) -> Error {
        let hints: Vec<&str> = self
            .opened
            .values()
            .filter_map(|opened| opened.hint.as_deref())
            .collect();
        if hints.is_empty() {
            return error;
        }
        err(format!("{error}\nhint: {}", hints.join("\nhint: ")))
    }

    /// The user's name for the registry at an address, else the project's, else the address.
    fn label(&self, source: &str) -> String {
        if let Some((name, _)) = self
            .config
            .by_source(source)
            .filter(|(name, _)| !self.config.is_transient(name))
        {
            return name.clone();
        }
        let key = normalise_source(source);
        self.aliases
            .iter()
            .find(|(_, source)| normalise_source(&self.absolute(source)) == key)
            .map(|(alias, _)| alias.clone())
            .unwrap_or(key)
    }
}

/// Splits "name" or "name@range".
fn parse_spec(spec: &str) -> Result<(String, Option<String>)> {
    let (name, wanted) = match spec.split_once('@') {
        Some((name, wanted)) => (name, Some(wanted.to_string())),
        None => (spec, None),
    };
    if !is_package_name(name) {
        return Err(err(format!("\"{name}\" is not a valid package name")));
    }
    if let Some(wanted) = &wanted {
        range::parse(wanted)?;
    }
    Ok((name.to_string(), wanted))
}

/// Hands the resolver each package from the registry it belongs to: the one the project
/// binds it to, else the one its parent came from, else the default.
struct ProjectSource<'a> {
    registries: &'a mut Registries,
    /// Packages the project binds to a registry, with its normalised address.
    bound: BTreeMap<String, String>,
    /// Dependencies that an earlier round looked up in the wrong registry, and where
    /// they belong.
    placed: BTreeMap<String, String>,
    /// The registry each package of the project was locked from. A package stays where
    /// it was installed from, also when the default registry changes later.
    locked: BTreeMap<String, String>,
    /// Where each package that was looked up came from.
    origin: BTreeMap<String, String>,
}

impl ProjectSource<'_> {
    fn source_of(&self, name: &str, requirer: Option<&str>) -> Result<String> {
        if let Some(source) = self.bound.get(name).or_else(|| self.placed.get(name)) {
            return Ok(source.clone());
        }
        match requirer {
            Some(requirer) => match self.origin.get(requirer) {
                Some(source) => Ok(source.clone()),
                None => self.registries.default_source(),
            },
            // --registry moves what the project does not bind; else it stays put.
            None => match self.locked.get(name) {
                Some(source) if self.registries.selected.is_none() => Ok(source.clone()),
                _ => self.registries.default_source(),
            },
        }
    }
}

impl Source for ProjectSource<'_> {
    fn versions(&mut self, name: &str, requirer: Option<&str>) -> Result<Option<Vec<VersionInfo>>> {
        let source = self.source_of(name, requirer)?;
        self.origin.insert(name.to_string(), source.clone());
        self.registries.open(&source)?.registry.versions(name)
    }
}

fn target_of(project: &Project, dir: &Path) -> Target {
    Target {
        packages_dir: project.packages_dir(dir),
        preserve: project.install.preserve.clone(),
    }
}

/// Brings the packages directory in line with `wanted`, writes the lockfile unless told
/// not to, and reports what changed.
fn apply(
    registries: &mut Registries,
    dir: &Path,
    project: &Project,
    previous: &Lockfile,
    wanted: Lockfile,
    write_lockfile: bool,
) -> Result<()> {
    let target = target_of(project, dir);
    let mut changed = 0usize;

    for (name, package) in &wanted.packages {
        let installed = install::installed_version(&target, name);
        // The same version from another registry is another archive, so the version on
        // disk is not enough: it has to be the archive the lockfile names.
        let same_archive = install::installed_integrity(&target, name).as_deref()
            == Some(package.integrity.as_str());
        if installed.as_deref() == Some(package.version.as_str()) && same_archive {
            continue;
        }
        let downloaded = registries
            .open(&package.registry)?
            .registry
            .download(&package.artifact);
        let bytes = downloaded.map_err(|error| registries.explain(error))?;
        install::install(
            &target,
            name,
            &package.version,
            &bytes,
            &package.integrity,
            &package.archive_prefix,
        )?;
        match installed {
            Some(old) if old == package.version => {
                println!("  {name} {old} (installed again)")
            }
            Some(old) => println!("  {name} {old} -> {}", package.version),
            None => println!("+ {name} {}", package.version),
        }
        changed += 1;
    }

    for name in previous
        .packages
        .keys()
        .filter(|name| !wanted.packages.contains_key(*name))
    {
        if install::uninstall(&target, name)? {
            println!("- {name}");
        } else {
            println!(
                "- {name} (kept local files in {})",
                target.packages_dir.join(name).display()
            );
        }
        changed += 1;
    }

    if write_lockfile {
        wanted.save(dir)?;
    }
    if changed == 0 {
        println!(
            "Already up to date ({} package{}).",
            wanted.packages.len(),
            if wanted.packages.len() == 1 { "" } else { "s" }
        );
    } else {
        println!(
            "{} package{} in {}",
            wanted.packages.len(),
            if wanted.packages.len() == 1 { "" } else { "s" },
            target.packages_dir.display()
        );
    }
    Ok(())
}

/// How often resolving is repeated to put dependencies in the registry of their parents.
const MAX_PLACEMENT_ROUNDS: usize = 8;

/// Resolves the project's packages and installs the result. `unlock` names the packages
/// whose pinned versions may move; `None` keeps every pin that still fits.
fn sync(
    registries: &mut Registries,
    dir: &Path,
    project: &Project,
    strict: bool,
    unlock: Option<&BTreeSet<String>>,
) -> Result<Lockfile> {
    let previous = Lockfile::load(dir)?;
    let mut locked = previous.versions();
    if let Some(unlock) = unlock {
        if unlock.is_empty() {
            locked.clear();
        } else {
            locked.retain(|name, _| !unlock.contains(name));
        }
    }
    let mut bound = BTreeMap::new();
    for (name, wanted) in &project.packages {
        if wanted.registry().is_some() {
            bound.insert(name.clone(), registries.source_of(wanted)?);
        }
    }
    // Where the packages of the project were installed from before.
    let locked_from: BTreeMap<String, String> = previous
        .packages
        .iter()
        .filter(|(name, package)| {
            project.packages.contains_key(*name) && !package.registry.is_empty()
        })
        .map(|(name, package)| (name.clone(), normalise_source(&package.registry)))
        .collect();
    let listed: BTreeSet<String> = project.packages.keys().cloned().collect();
    let ranges = project.ranges();
    let options = Options { locked, strict };

    // A dependency is looked up for the first package that needs it. When that turns out
    // to be the wrong registry in the end, resolve again with it put in the right one.
    let mut placed: BTreeMap<String, String> = BTreeMap::new();
    let mut rounds = 0;
    let (resolution, origin) = loop {
        let mut source = ProjectSource {
            registries: &mut *registries,
            bound: bound.clone(),
            placed: placed.clone(),
            locked: locked_from.clone(),
            origin: BTreeMap::new(),
        };
        let resolved = resolve::resolve(&ranges, &mut source, &options);
        let origin = source.origin;
        let resolution = resolved.map_err(|error| registries.explain(error))?;
        let moved = resolve::misplaced(&resolution, &origin, &listed);
        rounds += 1;
        if moved.is_empty() || rounds == MAX_PLACEMENT_ROUNDS {
            break (resolution, origin);
        }
        placed.extend(moved);
    };
    resolve::check_origins(&resolution, &origin, &listed)?;
    for skipped in &resolution.skipped {
        eprintln!(
            "warning: left out \"{}\" (needed by {}): it does not exist or you do not have access to it",
            skipped.name, skipped.required_by
        );
    }
    let wanted = Lockfile {
        lockfile_version: LOCKFILE_VERSION,
        packages: resolution
            .packages
            .iter()
            .map(|(name, info)| {
                let mut package = LockedPackage::from(info);
                package.registry = origin.get(name).cloned().unwrap_or_default();
                (name.clone(), package)
            })
            .collect(),
    };
    apply(registries, dir, project, &previous, wanted.clone(), true)?;
    Ok(wanted)
}

/// Binds the packages named on the command line to the registry given with `--registry`,
/// and lists that registry in the project under the user's name for it.
fn bind_to_registry(
    project: &mut Project,
    config: &Config,
    registry: &str,
    project_dir: &Path,
) -> Result<String> {
    let (name, entry) = config.registry(Some(registry))?;
    if let Some((alias, _)) = project
        .registries
        .iter()
        .find(|(_, source)| same_source(&absolute_source(project_dir, source), &entry.source))
    {
        return Ok(alias.clone());
    }
    // A registry given by its address has no name yet: take the one it gives itself.
    let name = if config.is_transient(&name) {
        let own = entry
            .descriptor
            .name
            .as_deref()
            .map(slug)
            .unwrap_or_default();
        let base = if is_registry_name(&own) {
            own
        } else {
            "registry".to_string()
        };
        let mut candidate = base.clone();
        let mut number = 2;
        while project.registries.contains_key(&candidate) {
            candidate = format!("{base}-{number}");
            number += 1;
        }
        candidate
    } else {
        name
    };
    if !is_registry_name(&name) {
        return Err(err(format!(
            "\"{name}\" cannot be used as a registry name in ctx.toml; add it to [registries] there under a name of lower-case letters, digits and \"-\""
        )));
    }
    if project.registries.contains_key(&name) {
        return Err(err(format!(
            "ctx.toml already lists a registry \"{name}\" with another address"
        )));
    }
    // Absolute, so that it means the same from the project directory.
    project
        .registries
        .insert(name.clone(), normalise_source(&entry.source));
    Ok(name)
}

fn cmd_install(registry_name: Option<&str>, args: InstallArgs) -> Result<()> {
    let dir = args.project.dir;
    let mut project = Project::load(&dir)?;

    if args.frozen {
        if !args.packages.is_empty() {
            return Err(err(
                "--frozen installs what ctx.lock lists and cannot add packages",
            ));
        }
        let lockfile = Lockfile::load(&dir)?;
        if lockfile.packages.is_empty() {
            return Err(err(format!(
                "--frozen needs a ctx.lock in {}",
                dir.display()
            )));
        }
        let mut registries = Registries::new(registry_name, &project, &dir)?;
        // A lockfile that no longer matches ctx.toml would install the wrong thing quietly.
        for (name, wanted) in &project.packages {
            let locked = lockfile.packages.get(name);
            let fits = locked
                .and_then(|package| semver::Version::parse(&package.version).ok())
                .is_some_and(|version| {
                    range::parse(wanted.range())
                        .is_ok_and(|wanted| range::matches(&wanted, &version))
                });
            if !fits {
                return Err(err(format!(
                    "ctx.lock does not match ctx.toml: \"{name}\" is wanted as \"{}\"; run `ctx install` without --frozen to update the lockfile",
                    wanted.range()
                )));
            }
            let locked_registry = locked.map(|package| package.registry.as_str());
            if let (Some(alias), Some(locked_registry)) = (wanted.registry(), locked_registry) {
                // A version 1 lockfile names no registry: that was the default one.
                let locked_registry = if locked_registry.is_empty() {
                    registries.default_source()?
                } else {
                    locked_registry.to_string()
                };
                let locked_registry = locked_registry.as_str();
                if !same_source(&registries.source_of(wanted)?, locked_registry) {
                    return Err(err(format!(
                        "ctx.lock does not match ctx.toml: \"{name}\" comes from the registry \"{alias}\" but was locked from {locked_registry}; run `ctx install` without --frozen to update the lockfile"
                    )));
                }
            }
        }
        // With no "previous" state nothing is removed; frozen installs only add or replace.
        return apply(
            &mut registries,
            &dir,
            &project,
            &lockfile,
            lockfile.clone(),
            false,
        );
    }

    // With packages on the command line, --registry says where those come from; the rest
    // of the project keeps resolving against the default registry.
    let (binding, default) = match registry_name {
        Some(registry) if !args.packages.is_empty() => (
            Some(bind_to_registry(
                &mut project,
                &load_config_selecting(Some(registry))?,
                registry,
                &dir,
            )?),
            None,
        ),
        other => (None, other),
    };

    let mut unpinned: Vec<String> = Vec::new();
    for spec in &args.packages {
        let (name, wanted) = parse_spec(spec)?;
        let known = project.packages.contains_key(&name);
        if let Some(alias) = &binding {
            let range = match (&wanted, project.packages.get(&name)) {
                (Some(wanted), _) => wanted.clone(),
                (None, Some(current)) => current.range().to_string(),
                (None, None) => "*".to_string(),
            };
            project
                .packages
                .insert(name.clone(), Wanted::new(range, Some(alias)));
        } else if let Some(wanted) = &wanted {
            project.set_range(&name, wanted.clone());
        } else if !known {
            project.set_range(&name, "*");
        }
        // Resolve against anything first; the range is written down afterwards.
        if wanted.is_none() && !known {
            unpinned.push(name);
        }
    }
    if project.packages.is_empty() {
        println!(
            "Nothing to install: {} lists no packages. Try `ctx install <package>`.",
            dir.join("ctx.toml").display()
        );
        return Ok(());
    }
    fs::create_dir_all(&dir).context(format!("cannot create {}", dir.display()))?;

    let mut registries = Registries::new(default, &project, &dir)?;
    // A token in CTX_TOKEN was given for the registry that was named, not for the default.
    if binding.is_some() {
        registries.token_for = registry_name.map(str::to_string);
    }
    let lockfile = sync(&mut registries, &dir, &project, args.strict, None)?;
    for name in unpinned {
        if let Some(package) = lockfile.packages.get(&name) {
            project.set_range(&name, format!("^{}", package.version));
        }
    }
    if !args.packages.is_empty() {
        project.save(&dir)?;
    }
    Ok(())
}

fn cmd_update(registry_name: Option<&str>, packages: Vec<String>, dir: PathBuf) -> Result<()> {
    let project = Project::load(&dir)?;
    if project.packages.is_empty() {
        return Err(err(format!(
            "{} lists no packages",
            dir.join("ctx.toml").display()
        )));
    }
    let lockfile = Lockfile::load(&dir)?;
    let mut unlock = BTreeSet::new();
    for spec in &packages {
        let (name, _) = parse_spec(spec)?;
        if !lockfile.packages.contains_key(&name) && !project.packages.contains_key(&name) {
            return Err(err(format!("\"{name}\" is not installed in this project")));
        }
        unlock.insert(name);
    }
    let mut registries = Registries::new(registry_name, &project, &dir)?;
    sync(&mut registries, &dir, &project, false, Some(&unlock))?;
    Ok(())
}

fn cmd_uninstall(registry_name: Option<&str>, packages: Vec<String>, dir: PathBuf) -> Result<()> {
    let mut project = Project::load(&dir)?;
    for spec in &packages {
        let (name, _) = parse_spec(spec)?;
        if project.packages.remove(&name).is_none() {
            return Err(err(format!(
                "\"{name}\" is not listed in ctx.toml; packages that are only dependencies go away with what needs them"
            )));
        }
    }
    project.save(&dir)?;
    if project.packages.is_empty() {
        // Nothing left to resolve, so no registry is needed.
        let previous = Lockfile::load(&dir)?;
        let target = target_of(&project, &dir);
        for name in previous.packages.keys() {
            install::uninstall(&target, name)?;
            println!("- {name}");
        }
        return Lockfile::default().save(&dir);
    }
    let mut registries = Registries::new(registry_name, &project, &dir)?;
    sync(&mut registries, &dir, &project, false, None)?;
    Ok(())
}

fn cmd_list(dir: PathBuf) -> Result<()> {
    let project = Project::load(&dir)?;
    let lockfile = Lockfile::load(&dir)?;
    let target = target_of(&project, &dir);
    if lockfile.packages.is_empty() {
        println!("No packages installed in {}.", dir.display());
        return Ok(());
    }
    // Where a package comes from only matters once a project uses more than one registry.
    let sources: BTreeSet<&str> = lockfile
        .packages
        .values()
        .map(|package| package.registry.as_str())
        .collect();
    let registries = if sources.len() > 1 {
        Some(Registries {
            config: Config::load()?,
            http: http()?,
            selected: None,
            token_for: None,
            project_dir: dir.clone(),
            aliases: project.registries.clone(),
            opened: BTreeMap::new(),
        })
    } else {
        None
    };
    for (name, package) in &lockfile.packages {
        let from = match &registries {
            Some(registries) if !package.registry.is_empty() => {
                format!("  from {}", registries.label(&package.registry))
            }
            _ => String::new(),
        };
        let state = match install::installed_version(&target, name) {
            Some(version) if version == package.version => String::new(),
            Some(version) => format!("  (on disk: {version}; run `ctx install`)"),
            None => "  (not on disk; run `ctx install`)".to_string(),
        };
        let role = if project.packages.contains_key(name) {
            ""
        } else {
            "  (dependency)"
        };
        println!(
            "{name} {} [{}]{from}{role}{state}",
            package.version, package.kind
        );
    }
    Ok(())
}

fn cmd_outdated(registry_name: Option<&str>, dir: PathBuf) -> Result<()> {
    let lockfile = Lockfile::load(&dir)?;
    let mut registries = Registries::new(registry_name, &Project::load(&dir)?, &dir)?;
    let mut any = false;
    for (name, package) in &lockfile.packages {
        let Some(versions) = registries
            .open(&package.registry)?
            .registry
            .versions(name)?
        else {
            continue;
        };
        let newest = versions
            .iter()
            .filter(|info| !info.yanked && info.version.pre.is_empty())
            .map(|info| &info.version)
            .max();
        if let Some(newest) = newest {
            if newest.to_string() != package.version
                && semver::Version::parse(&package.version).is_ok_and(|current| newest > &current)
            {
                println!("{name} {} -> {newest}", package.version);
                any = true;
            }
        }
    }
    if !any {
        println!("Everything is on its newest version.");
    }
    Ok(())
}

/// What a read-only command found out about one registry it looked in.
struct Looked {
    label: String,
    address: String,
    signed_in: bool,
    error: Option<String>,
}

fn looked_json(looked: &[Looked]) -> Value {
    looked
        .iter()
        .map(|registry| {
            json!({
                "name": registry.label,
                "address": registry.address,
                "signedIn": registry.signed_in,
                "error": registry.error,
            })
        })
        .collect()
}

/// A registry that could not be read: an error when it was the only one asked, else a
/// warning, so that the others still answer.
fn unreadable(looked: &mut Looked, error: Error, alone: bool) -> Result<()> {
    if alone {
        return Err(error);
    }
    eprintln!(
        "warning: cannot read the registry \"{}\": {error}",
        looked.label
    );
    looked.error = Some(error.to_string());
    Ok(())
}

fn version_json(info: &VersionInfo) -> Value {
    json!({
        "version": info.version.to_string(),
        "type": info.kind,
        "yanked": info.yanked,
        "integrity": info.integrity,
        "size": info.size,
        "dependencies": info.dependencies,
        "publishedAt": info.published_at,
        "publishedBy": info.published_by,
    })
}

/// The registries to look in for one package: where this project takes it from when it
/// does, else every registry the user added.
fn sources_for_package(registries: &Registries, dir: &Path, name: &str) -> Result<Vec<String>> {
    if registries.selected.is_none() {
        // What was installed says where it came from; a lockfile of version 1 records no
        // registry, which means the default one.
        if let Some(locked) = Lockfile::load(dir)
            .ok()
            .and_then(|lockfile| lockfile.packages.get(name).cloned())
        {
            return Ok(vec![if locked.registry.is_empty() {
                registries.default_source()?
            } else {
                normalise_source(&registries.absolute(&locked.registry))
            }]);
        }
        // Else what the project asks for: its binding, or the default registry.
        if let Some(wanted) = Project::load(dir)
            .ok()
            .and_then(|project| project.packages.get(name).cloned())
        {
            return Ok(vec![registries.source_of(&wanted)?]);
        }
    }
    registries.all_sources()
}

fn cmd_info(registry_name: Option<&str>, name: &str, as_json: bool) -> Result<()> {
    let dir = PathBuf::from(".");
    let project = Project::load(&dir).unwrap_or_default();
    let mut registries = Registries::new(registry_name, &project, &dir)?;
    let sources = sources_for_package(&registries, &dir, name)?;
    let alone = sources.len() == 1;

    struct Found {
        looked: usize,
        package: ctx_core::registry::PackageInfo,
        maintainers: Option<Vec<String>>,
        versions: Vec<VersionInfo>,
    }
    let mut looked: Vec<Looked> = Vec::new();
    let mut found: Vec<Found> = Vec::new();
    for source in &sources {
        let mut entry = Looked {
            label: registries.label(source),
            address: source.clone(),
            signed_in: false,
            error: None,
        };
        // Whether someone is signed in is known once the registry is open, also when
        // reading from it then fails.
        let read = registries.open(source).and_then(|opened| {
            let registry = &opened.registry;
            entry.signed_in = registry.is_signed_in();
            let Some(package) = registry.package(name)? else {
                return Ok(None);
            };
            // Only maintainers can see who maintains a package.
            let maintainers = registry.access(name)?.map(|access| access.maintainers);
            let versions = registry.versions(name)?.unwrap_or_default();
            Ok(Some((package, maintainers, versions)))
        });
        match read {
            Ok(result) => {
                if let Some((package, maintainers, versions)) = result {
                    found.push(Found {
                        looked: looked.len(),
                        package,
                        maintainers,
                        versions,
                    });
                }
            }
            Err(error) => unreadable(&mut entry, error, alone)?,
        }
        looked.push(entry);
    }

    if as_json {
        let results: Vec<Value> = found
            .iter()
            .map(|hit| {
                let registry = &looked[hit.looked];
                json!({
                    "registry": { "name": registry.label, "address": registry.address },
                    "name": hit.package.name,
                    "type": hit.package.kind,
                    "description": hit.package.description,
                    "visibility": hit.package.visibility,
                    "distTags": hit.package.dist_tags,
                    "maintainers": hit.maintainers,
                    "versions": hit.versions.iter().map(version_json).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "name": name,
                "found": !results.is_empty(),
                "results": results,
                "registries": looked_json(&looked),
            }))?
        );
        return Ok(());
    }

    if found.is_empty() {
        return Err(registries.explain(err(format!(
            "package \"{name}\" was not found, or you do not have access to it"
        ))));
    }
    // Where a package is only needs saying when more than one registry was asked.
    let several = !alone;
    for (index, hit) in found.iter().enumerate() {
        if several {
            if index > 0 {
                println!();
            }
            let registry = &looked[hit.looked];
            println!("registry: {} ({})", registry.label, registry.address);
        }
        let package = &hit.package;
        println!("{} [{}] {}", package.name, package.kind, package.visibility);
        if !package.description.is_empty() {
            println!("{}", package.description);
        }
        for (tag, version) in &package.dist_tags {
            println!("{tag}: {version}");
        }
        if let Some(maintainers) = &hit.maintainers {
            println!("maintainers: {}", maintainers.join(", "));
        }
        println!("versions:");
        for info in &hit.versions {
            let dependencies = if info.dependencies.is_empty() {
                String::new()
            } else {
                format!(
                    "  needs {}",
                    info.dependencies
                        .iter()
                        .map(|(name, wanted)| format!("{name}@{wanted}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            println!(
                "  {}{}{}{dependencies}",
                info.version,
                if info.yanked { "  (yanked)" } else { "" },
                info.published_by
                    .as_deref()
                    .map(|by| format!("  by {by}"))
                    .unwrap_or_default(),
            );
        }
    }
    Ok(())
}

fn cmd_search(registry_name: Option<&str>, query: Option<String>, as_json: bool) -> Result<()> {
    let dir = PathBuf::from(".");
    let mut registries = Registries::new(registry_name, &Project::default(), &dir)?;
    let sources = registries.all_sources()?;
    let alone = sources.len() == 1;
    let needle = query.unwrap_or_default().to_lowercase();

    let mut looked: Vec<Looked> = Vec::new();
    let mut hits: Vec<(usize, ctx_core::registry::PackageInfo)> = Vec::new();
    for source in &sources {
        let mut entry = Looked {
            label: registries.label(source),
            address: source.clone(),
            signed_in: false,
            error: None,
        };
        let read = registries.open(source).and_then(|opened| {
            entry.signed_in = opened.registry.is_signed_in();
            opened.registry.packages()
        });
        match read {
            Ok(packages) => {
                hits.extend(
                    packages
                        .into_iter()
                        .filter(|package| {
                            needle.is_empty()
                                || package.name.contains(&needle)
                                || package.description.to_lowercase().contains(&needle)
                        })
                        .map(|package| (looked.len(), package)),
                );
            }
            Err(error) => unreadable(&mut entry, error, alone)?,
        }
        looked.push(entry);
    }

    if as_json {
        let packages: Vec<Value> = hits
            .iter()
            .map(|(index, package)| {
                let registry = &looked[*index];
                json!({
                    "registry": { "name": registry.label, "address": registry.address },
                    "name": package.name,
                    "type": package.kind,
                    "description": package.description,
                    "visibility": package.visibility,
                    "latest": package.latest,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "packages": packages,
                "registries": looked_json(&looked),
            }))?
        );
        return Ok(());
    }

    if hits.is_empty() {
        let signed_out: Vec<&str> = looked
            .iter()
            .filter(|registry| !registry.signed_in && registry.error.is_none())
            .map(|registry| registry.label.as_str())
            .collect();
        println!(
            "No packages found{}.",
            match (alone, signed_out.is_empty()) {
                (_, true) => String::new(),
                (true, false) =>
                    " (you are not signed in; only public packages are visible)".to_string(),
                (false, false) => format!(
                    " (not signed in to {}; only public packages are visible there)",
                    signed_out.join(", ")
                ),
            }
        );
    }
    for (index, package) in &hits {
        // Where a package lives only needs saying when more than one registry was asked.
        let from = if alone {
            String::new()
        } else {
            format!("  ({})", looked[*index].label)
        };
        println!(
            "{} {} [{}] {}  {}{from}",
            package.name,
            package.latest.as_deref().unwrap_or("-"),
            package.kind,
            package.visibility,
            package.description
        );
    }
    Ok(())
}

/// The version of a package a spec asks for: the newest one its range allows. A yanked
/// version is only taken when it is asked for exactly.
fn pick_version(
    name: &str,
    wanted: Option<&str>,
    versions: Vec<VersionInfo>,
) -> Result<VersionInfo> {
    let range = wanted.map(range::parse).transpose()?;
    versions
        .into_iter()
        .filter(|info| match (&range, wanted) {
            (Some(range), Some(wanted)) => {
                range::matches(range, &info.version)
                    && (!info.yanked || info.version.to_string() == wanted.trim_start_matches('='))
            }
            _ => !info.yanked,
        })
        .max_by(|a, b| a.version.cmp(&b.version))
        .ok_or_else(|| {
            err(match wanted {
                Some(wanted) => format!("no version of \"{name}\" matches {wanted}"),
                None => format!("\"{name}\" has no version that can be downloaded"),
            })
        })
}

fn cmd_download(
    registry_name: Option<&str>,
    spec: &str,
    output: &Path,
    unpack: Option<&Path>,
    as_json: bool,
) -> Result<()> {
    let (name, wanted) = parse_spec(spec)?;
    let dir = PathBuf::from(".");
    let project = Project::load(&dir).unwrap_or_default();
    let mut registries = Registries::new(registry_name, &project, &dir)?;
    // One registry, as for installing: the one given, else the one this project takes the
    // package from, else the default. Never the first of several that happens to have it.
    let source = match sources_for_package(&registries, &dir, &name)?.as_slice() {
        [only] => only.clone(),
        _ => registries.default_source()?,
    };
    let label = registries.label(&source);

    let fetched = registries.open(&source).and_then(|opened| {
        let versions = opened.registry.versions(&name)?.ok_or_else(|| {
            err(format!(
                "package \"{name}\" was not found in the registry \"{label}\", or you do not have access to it"
            ))
        })?;
        let info = pick_version(&name, wanted.as_deref(), versions)?;
        let bytes = opened.registry.download(&info.artifact)?;
        Ok((info, bytes))
    });
    let (info, bytes) = fetched.map_err(|error| registries.explain(error))?;
    if archive::integrity(&bytes) != info.integrity {
        return Err(err(format!(
            "the archive of {name}@{} does not match the checksum the registry recorded; nothing was written",
            info.version
        )));
    }

    let (key, path) = match unpack {
        Some(dest) => {
            let occupied = fs::read_dir(dest)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false);
            if occupied || dest.is_file() {
                return Err(err(format!(
                    "{} is not empty; unpack into a directory that is empty or does not exist",
                    dest.display()
                )));
            }
            archive::unpack(&bytes, &info.archive_prefix, dest)?;
            ("directory", dest.to_path_buf())
        }
        None => {
            fs::create_dir_all(output).context(format!("cannot create {}", output.display()))?;
            let file = output.join(format!("{name}-{}.tgz", info.version));
            fs::write(&file, &bytes).context(format!("cannot write {}", file.display()))?;
            ("archive", file)
        }
    };

    if as_json {
        let mut result = version_json(&info);
        result["name"] = json!(name);
        result["registry"] = json!({ "name": label, "address": source });
        result["archivePrefix"] = json!(info.archive_prefix);
        result[key] = json!(path.to_string_lossy());
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!(
            "{name}@{} from \"{label}\" -> {}",
            info.version,
            path.display()
        );
    }
    Ok(())
}

fn cmd_pack(dir: &Path, output: Option<PathBuf>) -> Result<()> {
    let (manifest, bytes) = archive::pack(dir)?;
    let output = output
        .unwrap_or_else(|| PathBuf::from(format!("{}-{}.tgz", manifest.name, manifest.version)));
    fs::write(&output, &bytes).context(format!("cannot write {}", output.display()))?;
    println!(
        "{} ({} bytes, {})",
        output.display(),
        bytes.len(),
        archive::integrity(&bytes)
    );
    Ok(())
}

fn cmd_publish(registry_name: Option<&str>, path: &Path, tag: Option<&str>) -> Result<()> {
    let bytes = if path.is_dir() {
        archive::pack(path)?.1
    } else {
        fs::read(path).context(format!("cannot read {}", path.display()))?
    };
    let registry = open_registry(registry_name)?;
    let result = registry.publish(bytes, tag)?;
    let text = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string()
    };
    println!(
        "Published {}@{} ({})",
        text("name"),
        text("version"),
        text("integrity")
    );
    Ok(())
}

/// Splits a mixed list into email addresses and "@domain" entries, lower-cased.
fn split_who(who: &[String]) -> (Vec<String>, Vec<String>) {
    let mut emails = Vec::new();
    let mut domains = Vec::new();
    for entry in who {
        let entry = entry.trim().to_lowercase();
        match entry.strip_prefix('@') {
            Some(domain) => domains.push(domain.to_string()),
            None => emails.push(entry),
        }
    }
    (emails, domains)
}

fn cmd_create(registry_name: Option<&str>, args: CreateArgs) -> Result<()> {
    let (readers, reader_domains) = split_who(&args.readers);
    let registry = open_registry(registry_name)?;
    registry.create_package(&json!({
        "name": args.name,
        "type": args.kind,
        "description": args.description,
        "visibility": if args.public { "public" } else { "restricted" },
        "readers": readers,
        "readerDomains": reader_domains,
        "maintainers": args.maintainers,
        "trustedPublishers": args.trusted.iter().map(|repository| json!({ "provider": "github", "repository": repository })).collect::<Vec<_>>(),
    }))?;
    println!("Created {}", args.name);
    Ok(())
}

fn cmd_yank(registry_name: Option<&str>, spec: &str, undo: bool) -> Result<()> {
    let (name, version) = spec
        .split_once('@')
        .filter(|(name, version)| is_package_name(name) && semver::Version::parse(version).is_ok())
        .ok_or_else(|| err("expected name@version, for example team-handbook@1.2.0"))?;
    let registry = open_registry(registry_name)?;
    registry.yank(name, version, !undo)?;
    println!(
        "{} {name}@{version}",
        if undo { "Restored" } else { "Yanked" }
    );
    Ok(())
}

/// The access of a package, which only its maintainers may see.
fn load_access(registry: &Registry, name: &str) -> Result<AccessInfo> {
    registry.access(name)?.ok_or_else(|| {
        err(format!(
            "only maintainers of \"{name}\" can see or change who has access (or the package does not exist)"
        ))
    })
}

/// A list with some entries added or removed, without duplicates.
fn changed(current: &[String], entries: &[String], adding: bool) -> Vec<String> {
    let mut set: BTreeSet<String> = current.iter().cloned().collect();
    for entry in entries {
        if adding {
            set.insert(entry.clone());
        } else {
            set.remove(entry);
        }
    }
    set.into_iter().collect()
}

/// Adds people or domains to the access lists of a package, or removes them.
fn change_access(
    registry: &Registry,
    name: &str,
    who: &[String],
    maintainer: bool,
    adding: bool,
) -> Result<()> {
    let access = load_access(registry, name)?;
    let (emails, domains) = split_who(who);
    if maintainer && !domains.is_empty() {
        return Err(err(
            "a whole domain cannot be a maintainer; name the people",
        ));
    }
    let mut change = serde_json::Map::new();
    if maintainer {
        let maintainers = changed(&access.maintainers, &emails, adding);
        if maintainers.is_empty() {
            return Err(err("a package needs at least one maintainer"));
        }
        change.insert("maintainers".into(), json!(maintainers));
    } else {
        if !emails.is_empty() {
            change.insert(
                "readers".into(),
                json!(changed(&access.readers, &emails, adding)),
            );
        }
        if !domains.is_empty() {
            change.insert(
                "readerDomains".into(),
                json!(changed(&access.reader_domains, &domains, adding)),
            );
        }
    }
    registry.set_access(name, &Value::Object(change))
}

fn cmd_access(registry_name: Option<&str>, command: AccessCommand) -> Result<()> {
    let registry = open_registry(registry_name)?;
    let list = |items: &[String]| {
        if items.is_empty() {
            "-".to_string()
        } else {
            items.join(", ")
        }
    };
    match command {
        AccessCommand::List { package } => {
            let access = load_access(&registry, &package)?;
            println!("visibility:   {}", access.visibility);
            println!("maintainers:  {}", list(&access.maintainers));
            println!("readers:      {}", list(&access.readers));
            println!("domains:      {}", list(&access.reader_domains));
            for publisher in &access.trusted_publishers {
                let limits: Vec<String> = [
                    publisher
                        .workflow
                        .as_ref()
                        .map(|workflow| format!("workflow {workflow}")),
                    publisher
                        .git_ref
                        .as_ref()
                        .map(|git_ref| format!("ref {git_ref}")),
                    publisher
                        .environment
                        .as_ref()
                        .map(|environment| format!("environment {environment}")),
                ]
                .into_iter()
                .flatten()
                .collect();
                println!(
                    "publisher:    {}{}",
                    publisher.repository,
                    if limits.is_empty() {
                        "  (any workflow, any branch)".to_string()
                    } else {
                        format!("  ({})", limits.join(", "))
                    }
                );
            }
        }
        AccessCommand::Grant {
            package,
            who,
            maintainer,
        } => {
            change_access(&registry, &package, &who, maintainer, true)?;
            println!("Updated access to {package}");
        }
        AccessCommand::Revoke {
            package,
            who,
            maintainer,
        } => {
            change_access(&registry, &package, &who, maintainer, false)?;
            println!("Updated access to {package}");
        }
        AccessCommand::Trust {
            package,
            repository,
            workflow,
            git_ref,
            environment,
        } => {
            let access = load_access(&registry, &package)?;
            let repository = repository.trim().to_lowercase();
            if repository.split('/').count() != 2 || repository.split('/').any(str::is_empty) {
                return Err(err("expected a GitHub repository as owner/repo"));
            }
            // A bare file name means a workflow in the trusted repository itself.
            let workflow = workflow.map(|workflow| {
                let workflow = workflow.trim().to_lowercase();
                if workflow.contains('/') {
                    workflow
                } else {
                    format!("{repository}/.github/workflows/{workflow}")
                }
            });
            let mut publishers: Vec<TrustedPublisher> = access
                .trusted_publishers
                .iter()
                .filter(|entry| entry.repository != repository)
                .cloned()
                .collect();
            publishers.push(TrustedPublisher {
                provider: "github".into(),
                repository: repository.clone(),
                workflow,
                git_ref,
                environment,
            });
            registry.set_access(&package, &json!({ "trustedPublishers": publishers }))?;
            println!("{package} now trusts {repository}");
        }
        AccessCommand::Untrust {
            package,
            repository,
        } => {
            let access = load_access(&registry, &package)?;
            let repository = repository.trim().to_lowercase();
            let publishers: Vec<&TrustedPublisher> = access
                .trusted_publishers
                .iter()
                .filter(|entry| entry.repository != repository)
                .collect();
            if publishers.len() == access.trusted_publishers.len() {
                return Err(err(format!("{package} does not trust {repository}")));
            }
            registry.set_access(&package, &json!({ "trustedPublishers": publishers }))?;
            println!("{package} no longer trusts {repository}");
        }
        AccessCommand::Visibility {
            package,
            visibility,
        } => {
            registry.set_access(&package, &json!({ "visibility": visibility }))?;
            println!("{package} is now {visibility}");
        }
    }
    Ok(())
}

fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

fn cmd_registry(command: RegistryCommand) -> Result<()> {
    // Adding a registry must not wait for another one: only fetch the built-in registry
    // for the commands that show or pick from the list.
    let mut config = match command {
        RegistryCommand::Add { .. } | RegistryCommand::Remove { .. } => Config::load()?,
        _ => load_config_for(false)?,
    };
    let is_builtin =
        |source: &str| builtin_registry().is_some_and(|builtin| same_source(builtin, source));
    match command {
        RegistryCommand::Add { source, name } => {
            let descriptor = fetch_descriptor(&source)?;
            let name = name
                .or_else(|| descriptor.name.as_deref().map(slug))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| slug(&descriptor.firebase.project_id));
            // One address under two names would make it unclear whose sign-in applies.
            if let Some((known, _)) = config
                .by_source(&source)
                .filter(|(known, _)| **known != name)
            {
                return Err(err(format!(
                    "that registry is already added as \"{known}\""
                )));
            }
            if is_builtin(&source) {
                config.builtin_disabled = false;
            }
            // The address identifies the registry from now on, also from another directory.
            let source = normalise_source(&source);
            config
                .registries
                .insert(name.clone(), RegistryEntry { source, descriptor });
            if config.default_registry.is_none() {
                config.default_registry = Some(name.clone());
            }
            config.save()?;
            println!(
                "Added registry \"{name}\"{}",
                if config.default_registry.as_deref() == Some(&name) {
                    " (default)"
                } else {
                    ""
                }
            );
        }
        RegistryCommand::List => {
            if config.registries.is_empty() {
                println!("No registries configured. Add one with `ctx registry add <url>`.");
            }
            for (name, entry) in &config.registries {
                let marker = if config.default_registry.as_deref() == Some(name) {
                    "*"
                } else {
                    " "
                };
                println!("{marker} {name}  {}", entry.source);
            }
        }
        RegistryCommand::Use { name } => {
            if !config.registries.contains_key(&name) {
                return Err(err(format!("unknown registry \"{name}\"")));
            }
            config.default_registry = Some(name.clone());
            config.save()?;
            println!("Default registry is now \"{name}\"");
        }
        RegistryCommand::Remove { name } => {
            let Some(removed) = config.registries.remove(&name) else {
                // The built-in registry can be refused before it was ever reached.
                if name == BUILTIN_NAME && builtin_registry().is_some() {
                    config.builtin_disabled = true;
                    config.save()?;
                    println!("The built-in registry \"{name}\" will not be added");
                    return Ok(());
                }
                return Err(err(format!("unknown registry \"{name}\"")));
            };
            // Remember the choice, or the built-in registry would be back on the next run.
            if is_builtin(&removed.source) {
                config.builtin_disabled = true;
            }
            if config.default_registry.as_deref() == Some(&name) {
                config.default_registry = None;
            }
            config.save()?;
            let mut credentials = Credentials::load()?;
            if credentials.sessions.remove(&name).is_some() {
                credentials.save()?;
            }
            println!("Removed registry \"{name}\"");
        }
    }
    Ok(())
}

fn cmd_login(registry_name: Option<&str>, dev_email: Option<String>) -> Result<()> {
    let config = load_config_selecting(registry_name)?;
    let (name, entry) = config.registry(registry_name)?;
    require_added(&config, &name)?;
    let http = http()?;
    let session = match dev_email {
        Some(email) => auth::sign_in_emulated(&http, &entry.descriptor, &email)?,
        None => auth::sign_in_with_browser(&http, &entry.descriptor, |line| eprintln!("{line}"))?,
    };
    let email = session.email.clone();
    let mut credentials = Credentials::load()?;
    credentials.sessions.insert(name.clone(), session);
    credentials.save()?;
    println!("Signed in to \"{name}\" as {email}");
    Ok(())
}

fn cmd_logout(registry_name: Option<&str>) -> Result<()> {
    let config = load_config_selecting(registry_name)?;
    let (name, _) = config.registry(registry_name)?;
    require_added(&config, &name)?;
    let mut credentials = Credentials::load()?;
    if credentials.sessions.remove(&name).is_some() {
        credentials.save()?;
        println!("Signed out of \"{name}\"");
    } else {
        println!("You were not signed in to \"{name}\"");
    }
    Ok(())
}

fn cmd_whoami(registry_name: Option<&str>) -> Result<()> {
    let config = load_config_selecting(registry_name)?;
    let (name, entry) = config.registry(registry_name)?;
    match selected_token(&http()?, &config, &name, &entry.descriptor)? {
        Some(token) => match auth::email_of(&token) {
            Some(email) => println!("{email} (registry \"{name}\")"),
            None => println!(
                "Signed in to \"{name}\" with a token that carries no email address (a CI token)"
            ),
        },
        None => println!("Not signed in to \"{name}\". Run `ctx login`."),
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let registry = cli.registry.as_deref();
    match cli.command {
        Command::Registry { command } => cmd_registry(command),
        Command::Login { dev_email } => cmd_login(registry, dev_email),
        Command::Logout => cmd_logout(registry),
        Command::Whoami => cmd_whoami(registry),
        Command::Install(args) => cmd_install(registry, args),
        Command::Update { packages, project } => cmd_update(registry, packages, project.dir),
        Command::Uninstall { packages, project } => cmd_uninstall(registry, packages, project.dir),
        Command::List { project } => cmd_list(project.dir),
        Command::Outdated { project } => cmd_outdated(registry, project.dir),
        Command::Info { package, json } => cmd_info(registry, &package, json),
        Command::Search { query, json } => cmd_search(registry, query, json),
        Command::Download {
            spec,
            output,
            unpack,
            json,
        } => cmd_download(registry, &spec, &output, unpack.as_deref(), json),
        Command::Pack { dir, output } => cmd_pack(&dir, output),
        Command::Publish { path, tag } => cmd_publish(registry, &path, tag.as_deref()),
        Command::Create(args) => cmd_create(registry, args),
        Command::Yank { spec, undo } => cmd_yank(registry, &spec, undo),
        Command::Access { command } => cmd_access(registry, command),
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_token_variable_after_the_registry() {
        assert_eq!(token_variable("acme"), "CTX_TOKEN_ACME");
        assert_eq!(token_variable("acme-internal"), "CTX_TOKEN_ACME_INTERNAL");
    }

    #[test]
    fn the_general_token_only_goes_to_the_selected_registry() {
        let named = || Some("named".to_string());
        let general = || Some("general".to_string());
        assert_eq!(
            environment_token(None, general(), true).as_deref(),
            Some("general")
        );
        assert_eq!(environment_token(None, general(), false), None);
        assert_eq!(
            environment_token(named(), general(), false).as_deref(),
            Some("named")
        );
        assert_eq!(
            environment_token(named(), general(), true).as_deref(),
            Some("named")
        );
    }

    #[test]
    fn binds_packages_to_a_registry_the_user_knows() {
        let descriptor = Descriptor::parse(
            r#"{"schemaVersion":1,"firebase":{"projectId":"p","apiKey":"k","storageBucket":"b"},"api":"https://registry.acme.example/v1"}"#,
        )
        .unwrap();
        let mut config = Config::default();
        config.registries.insert(
            "acme".into(),
            RegistryEntry {
                source: "https://registry.acme.example".into(),
                descriptor,
            },
        );

        let mut project = Project::default();
        assert_eq!(
            bind_to_registry(&mut project, &config, "acme", Path::new(".")).unwrap(),
            "acme"
        );
        assert_eq!(project.registries["acme"], "https://registry.acme.example");

        // A project that already lists the address keeps its own name for it.
        let mut named = Project::default();
        named
            .registries
            .insert("company".into(), "https://registry.acme.example/".into());
        assert_eq!(
            bind_to_registry(&mut named, &config, "acme", Path::new(".")).unwrap(),
            "company"
        );
        assert_eq!(named.registries.len(), 1);

        let mut taken = Project::default();
        taken
            .registries
            .insert("acme".into(), "https://elsewhere.example".into());
        assert!(bind_to_registry(&mut taken, &config, "acme", Path::new(".")).is_err());
        assert!(
            bind_to_registry(&mut Project::default(), &config, "nowhere", Path::new(".")).is_err()
        );
    }

    #[test]
    fn a_descriptor_path_in_a_project_is_read_from_the_project_directory() {
        let work = tempfile::tempdir().unwrap();
        let project_dir = work.path().join("app");
        fs::create_dir_all(&project_dir).unwrap();
        let descriptor_path = project_dir.join("registry.json");
        let raw = r#"{"schemaVersion":1,"firebase":{"projectId":"p","apiKey":"k","storageBucket":"b"},"api":"https://registry.acme.example/v1"}"#;
        fs::write(&descriptor_path, raw).unwrap();

        let mut config = Config::default();
        config.registries.insert(
            "acme".into(),
            RegistryEntry {
                source: descriptor_path.to_string_lossy().into_owned(),
                descriptor: Descriptor::parse(raw).unwrap(),
            },
        );
        // The project names the same file relative to itself, whatever the working directory.
        let mut project = Project::default();
        project
            .registries
            .insert("company".into(), "registry.json".into());
        assert_eq!(
            bind_to_registry(&mut project, &config, "acme", &project_dir).unwrap(),
            "company"
        );
        assert_eq!(project.registries.len(), 1);
    }
}
