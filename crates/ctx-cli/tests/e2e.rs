//! End-to-end test of the `ctx` binary against a registry running on the Firebase
//! emulators. Run it with `scripts/e2e.sh`; without `CTX_E2E=1` it does nothing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use ctx_core::reqwest::blocking::Client;
use serde_json::{Value, json};

const FIRESTORE: &str = "http://127.0.0.1:8085/v1/projects/demo-ctx/databases/(default)/documents";

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Output {
    fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

/// One person: their own config directory, so their own registry list and session.
struct Person {
    config: tempfile::TempDir,
}

impl Person {
    fn new() -> Person {
        let person = Person {
            config: tempfile::tempdir().unwrap(),
        };
        let descriptor =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../registry/emulator-registry.json");
        person.ok(
            Path::new("."),
            &["registry", "add", descriptor.to_str().unwrap()],
        );
        person
    }

    fn signed_in(email: &str) -> Person {
        let person = Person::new();
        let out = person.ok(Path::new("."), &["login", "--dev-email", email]);
        assert!(out.stdout.contains(&format!("as {email}")), "{}", out.all());
        person
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.run_with(cwd, args, &[])
    }

    /// Runs a command with extra environment variables, as a CI job would set them.
    fn run_with(&self, cwd: &Path, args: &[&str], variables: &[(&str, &str)]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
            .args(args)
            .current_dir(cwd)
            .env("CTX_CONFIG_DIR", self.config.path())
            .env_remove("CTX_TOKEN")
            .envs(variables.iter().copied())
            .output()
            .expect("cannot run ctx");
        Output {
            ok: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Runs a command that must succeed.
    fn ok(&self, cwd: &Path, args: &[&str]) -> Output {
        let out = self.run(cwd, args);
        assert!(out.ok, "`ctx {}` failed:\n{}", args.join(" "), out.all());
        out
    }

    /// Runs a command that must fail, and returns what it said.
    fn fails(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert!(
            !out.ok,
            "`ctx {}` should have failed:\n{}",
            args.join(" "),
            out.all()
        );
        out.stderr
    }
}

/// Writes a package directory and returns its path.
fn package(
    root: &Path,
    name: &str,
    version: &str,
    dependencies: &[(&str, &str)],
    body: &str,
) -> PathBuf {
    let dir = root.join(format!("{name}-{version}"));
    fs::create_dir_all(dir.join("docs")).unwrap();
    let dependencies: serde_json::Map<String, Value> = dependencies
        .iter()
        .map(|(name, range)| (name.to_string(), json!(range)))
        .collect();
    fs::write(
        dir.join("manifest.json"),
        json!({ "schemaVersion": 1, "name": name, "version": version, "type": "project", "description": format!("{name} for the e2e test"), "dependencies": dependencies })
            .to_string(),
    )
    .unwrap();
    fs::write(dir.join("README.md"), format!("# {name}\n")).unwrap();
    fs::write(dir.join("docs/body.md"), body).unwrap();
    dir
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

#[test]
fn publish_install_update_and_access() {
    if std::env::var("CTX_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: run scripts/e2e.sh to test against the Firebase emulators");
        return;
    }

    // Unique names, so the test can run again against the same emulators.
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        % 100_000_000;
    let base = format!("base-{id}");
    let app = format!("app-{id}");
    let secret = format!("secret-{id}");
    let bundle = format!("bundle-{id}");
    let open = format!("open-{id}");
    let owner_email = format!("owner-{id}@example.dev");
    let reader_email = format!("reader-{id}@example.dev");

    // The emulator accepts "Bearer owner" as an administrator; make the owner a creator.
    let seeded = Client::new()
        .patch(format!("{FIRESTORE}/registry/config"))
        .bearer_auth("owner")
        .json(&json!({ "fields": { "creators": { "arrayValue": { "values": [{ "stringValue": owner_email }] } } } }))
        .send()
        .expect("is the Firestore emulator running?");
    assert!(
        seeded.status().is_success(),
        "{}",
        seeded.text().unwrap_or_default()
    );

    let work = tempfile::tempdir().unwrap();
    let sources = work.path().join("sources");
    let owner = Person::signed_in(&owner_email);
    let reader = Person::signed_in(&reader_email);
    let stranger = Person::signed_in(&format!("stranger-{id}@elsewhere.dev"));
    let anonymous = Person::new();
    let cwd = work.path();

    assert!(owner.ok(cwd, &["whoami"]).stdout.contains(&owner_email));
    assert!(
        anonymous
            .ok(cwd, &["whoami"])
            .stdout
            .contains("Not signed in")
    );

    // --- Publishing -------------------------------------------------------------------
    let base_1_0 = package(&sources, &base, "1.0.0", &[], "base one\n");
    let app_1_0 = package(&sources, &app, "1.0.0", &[(&base, "^1.0.0")], "app one\n");
    assert!(
        owner
            .ok(cwd, &["publish", base_1_0.to_str().unwrap()])
            .stdout
            .contains(&format!("Published {base}@1.0.0"))
    );
    owner.ok(cwd, &["publish", app_1_0.to_str().unwrap()]);

    let again = owner.fails(cwd, &["publish", base_1_0.to_str().unwrap()]);
    assert!(again.contains("already published"), "{again}");

    let not_creator = reader.fails(
        cwd,
        &[
            "publish",
            package(&sources, &format!("mine-{id}"), "1.0.0", &[], "x")
                .to_str()
                .unwrap(),
        ],
    );
    assert!(
        not_creator.contains("not allowed to create packages"),
        "{not_creator}"
    );
    let not_maintainer = reader.fails(
        cwd,
        &[
            "publish",
            package(&sources, &base, "9.9.9", &[], "x")
                .to_str()
                .unwrap(),
        ],
    );
    assert!(
        not_maintainer.contains("not allowed to publish"),
        "{not_maintainer}"
    );
    let signed_out = anonymous.fails(cwd, &["publish", base_1_0.to_str().unwrap()]);
    assert!(signed_out.contains("not signed in"), "{signed_out}");

    // --- Access -----------------------------------------------------------------------
    let project = work.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let denied = reader.fails(&project, &["install", &app]);
    assert!(
        denied.contains("was not found in the registry, or you do not have access"),
        "{denied}"
    );
    assert!(
        !project.join("ctx.toml").exists() && !project.join(".ctx").exists(),
        "a failed install must leave nothing behind"
    );
    assert!(!reader.ok(cwd, &["search"]).stdout.contains(&app));

    owner.ok(cwd, &["access", "grant", &app, &reader_email]);
    owner.ok(cwd, &["access", "grant", &base, &reader_email]);
    assert!(
        owner
            .ok(cwd, &["access", "list", &app])
            .stdout
            .contains(&reader_email)
    );
    let not_yours = reader.fails(cwd, &["access", "grant", &app, "someone@example.dev"]);
    assert!(not_yours.contains("only maintainers"), "{not_yours}");
    // A reader can use the package but cannot see who else has access.
    assert!(
        reader
            .fails(cwd, &["access", "list", &app])
            .contains("only maintainers")
    );
    assert!(
        !reader
            .ok(cwd, &["info", &app])
            .stdout
            .contains("maintainers:")
    );
    assert!(
        owner
            .ok(cwd, &["info", &app])
            .stdout
            .contains(&format!("maintainers: {owner_email}"))
    );

    // Handing a package over: a second maintainer can change access, and a removed one cannot.
    owner.ok(
        cwd,
        &["access", "grant", &base, &reader_email, "--maintainer"],
    );
    reader.ok(cwd, &["access", "grant", &base, "third@example.dev"]);
    assert!(
        owner
            .ok(cwd, &["access", "list", &base])
            .stdout
            .contains("third@example.dev")
    );
    owner.ok(
        cwd,
        &["access", "revoke", &base, &reader_email, "--maintainer"],
    );
    assert!(
        reader
            .fails(cwd, &["access", "revoke", &base, "third@example.dev"])
            .contains("only maintainers")
    );
    owner.ok(cwd, &["access", "revoke", &base, "third@example.dev"]);
    assert!(
        owner
            .fails(
                cwd,
                &["access", "revoke", &base, &owner_email, "--maintainer"]
            )
            .contains("at least one maintainer")
    );

    // --- Installing -------------------------------------------------------------------
    let installed = reader.ok(&project, &["install", &app]);
    assert!(
        installed.stdout.contains(&format!("+ {app} 1.0.0"))
            && installed.stdout.contains(&format!("+ {base} 1.0.0")),
        "{}",
        installed.all()
    );
    assert_eq!(
        read(project.join(format!(".ctx/packages/{app}/docs/body.md"))),
        "app one\n"
    );
    assert_eq!(
        read(project.join(format!(".ctx/packages/{base}/docs/body.md"))),
        "base one\n"
    );
    assert!(read(project.join("ctx.toml")).contains(&format!("{app} = \"^1.0.0\"")));
    assert!(
        !read(project.join("ctx.toml")).contains(&base),
        "dependencies are not written to ctx.toml"
    );
    let lock: Value = serde_json::from_str(&read(project.join("ctx.lock"))).unwrap();
    assert_eq!(lock["packages"][&app]["version"], "1.0.0");
    assert!(
        lock["packages"][&base]["integrity"]
            .as_str()
            .unwrap()
            .starts_with("sha256-")
    );

    let listed = reader.ok(&project, &["list"]).stdout;
    assert!(
        listed.contains(&format!("{app} 1.0.0")) && listed.contains("(dependency)"),
        "{listed}"
    );
    assert!(reader.ok(cwd, &["search", "app-"]).stdout.contains(&app));
    assert!(
        reader
            .ok(cwd, &["info", &app])
            .stdout
            .contains(&format!("needs {base}@^1.0.0"))
    );

    let no_access = stranger.fails(&work.path().join("project"), &["info", &app]);
    assert!(
        no_access.contains("was not found, or you do not have access"),
        "{no_access}"
    );
    assert!(!stranger.ok(cwd, &["search"]).stdout.contains(&app));

    // --- Updating ---------------------------------------------------------------------
    owner.ok(
        cwd,
        &[
            "publish",
            package(&sources, &base, "1.1.0", &[], "base one-one\n")
                .to_str()
                .unwrap(),
        ],
    );
    assert!(
        reader
            .ok(&project, &["install"])
            .stdout
            .contains("Already up to date"),
        "the lockfile pins 1.0.0"
    );
    assert!(
        reader
            .ok(&project, &["outdated"])
            .stdout
            .contains(&format!("{base} 1.0.0 -> 1.1.0"))
    );
    assert!(
        reader
            .ok(&project, &["update"])
            .stdout
            .contains(&format!("{base} 1.0.0 -> 1.1.0"))
    );
    assert_eq!(
        read(project.join(format!(".ctx/packages/{base}/docs/body.md"))),
        "base one-one\n"
    );
    assert!(
        reader
            .ok(&project, &["outdated"])
            .stdout
            .contains("newest version")
    );

    // A fresh checkout with the same lockfile gets the same versions.
    let checkout = work.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    fs::copy(project.join("ctx.toml"), checkout.join("ctx.toml")).unwrap();
    fs::copy(project.join("ctx.lock"), checkout.join("ctx.lock")).unwrap();
    reader.ok(&checkout, &["install", "--frozen"]);
    assert_eq!(
        read(checkout.join(format!(".ctx/packages/{base}/docs/body.md"))),
        "base one-one\n"
    );

    // A lockfile that no longer matches ctx.toml is refused instead of installed quietly.
    let drifted = work.path().join("drifted");
    fs::create_dir_all(&drifted).unwrap();
    fs::copy(project.join("ctx.lock"), drifted.join("ctx.lock")).unwrap();
    fs::write(
        drifted.join("ctx.toml"),
        format!("[packages]\n{app} = \"^9.0.0\"\n"),
    )
    .unwrap();
    let mismatch = reader.fails(&drifted, &["install", "--frozen"]);
    assert!(
        mismatch.contains("ctx.lock does not match ctx.toml"),
        "{mismatch}"
    );
    assert!(!drifted.join(".ctx").exists());

    // --- Trusted publishers ------------------------------------------------------------
    owner.ok(
        cwd,
        &[
            "access",
            "trust",
            &app,
            "Acme/Handbook",
            "--workflow",
            "release.yml",
            "--ref",
            "refs/heads/main",
        ],
    );
    let trusted = owner.ok(cwd, &["access", "list", &app]).stdout;
    assert!(
        trusted.contains("acme/handbook  (workflow acme/handbook/.github/workflows/release.yml, ref refs/heads/main)"),
        "{trusted}"
    );
    owner.ok(cwd, &["access", "trust", &app, "acme/handbook"]);
    assert!(
        owner
            .ok(cwd, &["access", "list", &app])
            .stdout
            .contains("acme/handbook  (any workflow, any branch)")
    );
    assert!(
        reader
            .fails(cwd, &["access", "trust", &app, "mallory/repo"])
            .contains("only maintainers")
    );
    owner.ok(cwd, &["access", "untrust", &app, "acme/handbook"]);
    assert!(
        !owner
            .ok(cwd, &["access", "list", &app])
            .stdout
            .contains("publisher:")
    );
    assert!(
        owner
            .fails(cwd, &["access", "untrust", &app, "acme/handbook"])
            .contains("does not trust")
    );

    // --- Yanking ----------------------------------------------------------------------
    owner.ok(cwd, &["yank", &format!("{base}@1.1.0")]);
    let fresh = work.path().join("fresh");
    fs::create_dir_all(&fresh).unwrap();
    assert!(
        reader
            .ok(&fresh, &["install", &app])
            .stdout
            .contains(&format!("+ {base} 1.0.0")),
        "a yanked version is not selected"
    );
    assert!(
        reader
            .ok(&project, &["install"])
            .stdout
            .contains("Already up to date"),
        "a pinned yanked version stays"
    );
    assert!(
        reader
            .fails(cwd, &["yank", &format!("{base}@1.0.0")])
            .contains("not allowed")
    );
    owner.ok(cwd, &["yank", &format!("{base}@1.1.0"), "--undo"]);

    // --- A dependency the reader cannot see -------------------------------------------
    owner.ok(
        cwd,
        &[
            "publish",
            package(&sources, &secret, "1.0.0", &[], "secret\n")
                .to_str()
                .unwrap(),
        ],
    );
    owner.ok(
        cwd,
        &[
            "publish",
            package(
                &sources,
                &bundle,
                "1.0.0",
                &[(&secret, "*"), (&base, "*")],
                "bundle\n",
            )
            .to_str()
            .unwrap(),
        ],
    );
    owner.ok(cwd, &["access", "grant", &bundle, &reader_email]);
    let partial = work.path().join("partial");
    fs::create_dir_all(&partial).unwrap();
    let strict = reader.fails(&partial, &["install", &bundle, "--strict"]);
    assert!(strict.contains(&secret), "{strict}");
    let lenient = reader.ok(&partial, &["install", &bundle]);
    assert!(
        lenient.stderr.contains(&format!("left out \"{secret}\"")),
        "{}",
        lenient.all()
    );
    assert!(partial.join(format!(".ctx/packages/{bundle}")).is_dir());
    assert!(!partial.join(format!(".ctx/packages/{secret}")).exists());

    // --- A custom install directory with preserved local files -------------------------
    let home = work.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("ctx.toml"),
        "[install]\ndir = \"layers\"\npreserve = [\".local\"]\n",
    )
    .unwrap();
    reader.ok(&home, &["install", &format!("{base}@1.0.0")]);
    assert!(home.join(format!("layers/{base}/manifest.json")).is_file());
    fs::create_dir_all(home.join(format!("layers/{base}/.local"))).unwrap();
    fs::write(home.join(format!("layers/{base}/.local/notes.md")), "mine").unwrap();
    reader.ok(&home, &["install", &format!("{base}@^1.1.0")]);
    assert_eq!(
        read(home.join(format!("layers/{base}/docs/body.md"))),
        "base one-one\n"
    );
    assert_eq!(
        read(home.join(format!("layers/{base}/.local/notes.md"))),
        "mine"
    );
    assert!(
        read(home.join("ctx.toml")).contains("dir = \"layers\""),
        "install settings survive a rewrite of ctx.toml"
    );

    // --- Uninstalling -----------------------------------------------------------------
    let removed = reader.ok(&project, &["uninstall", &app]).stdout;
    assert!(
        removed.contains(&format!("- {app}")) && removed.contains(&format!("- {base}")),
        "{removed}"
    );
    assert!(!project.join(format!(".ctx/packages/{app}")).exists());
    assert!(!project.join(format!(".ctx/packages/{base}")).exists());
    assert!(
        reader
            .fails(&project, &["uninstall", &app])
            .contains("not listed in ctx.toml")
    );

    // --- Public packages need no sign-in ------------------------------------------------
    owner.ok(
        cwd,
        &[
            "create",
            &open,
            "--type",
            "project",
            "--public",
            "--description",
            "open to all",
        ],
    );
    owner.ok(
        cwd,
        &[
            "publish",
            package(&sources, &open, "1.0.0", &[], "open\n")
                .to_str()
                .unwrap(),
        ],
    );
    let public = work.path().join("public");
    fs::create_dir_all(&public).unwrap();
    anonymous.ok(&public, &["install", &open]);
    assert_eq!(
        read(public.join(format!(".ctx/packages/{open}/docs/body.md"))),
        "open\n"
    );
    assert!(anonymous.ok(cwd, &["search"]).stdout.contains(&open));
    owner.ok(cwd, &["access", "visibility", &open, "restricted"]);
    assert!(
        anonymous
            .fails(&public, &["info", &open])
            .contains("was not found")
    );

    // --- Several registries in one project ---------------------------------------------
    // The emulators serve one project, so the second registry is the same one under
    // another address. What tells them apart is who is signed in where: Alice at the
    // first, Bob at the second, each with access to other packages. A package therefore
    // only installs when it is fetched from the registry it is bound to.
    let left = format!("left-{id}");
    let right = format!("right-{id}");
    let inner = format!("inner-{id}");
    let alice_email = format!("alice-{id}@example.dev");
    let bob_email = format!("bob-{id}@example.dev");
    for (name, dependencies) in [
        (&left, vec![]),
        (&inner, vec![]),
        (&right, vec![(inner.as_str(), "^1.0.0")]),
    ] {
        owner.ok(
            cwd,
            &[
                "publish",
                package(
                    &sources,
                    name,
                    "1.0.0",
                    &dependencies,
                    &format!("{name} one\n"),
                )
                .to_str()
                .unwrap(),
            ],
        );
    }
    owner.ok(cwd, &["access", "grant", &left, &alice_email]);
    owner.ok(cwd, &["access", "grant", &right, &bob_email]);
    owner.ok(cwd, &["access", "grant", &inner, &bob_email]);

    let second = work.path().join("second-registry.json");
    fs::write(
        &second,
        read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../registry/emulator-registry.json"))
            .replace("\"name\": \"local\"", "\"name\": \"second\""),
    )
    .unwrap();
    let second = second.to_str().unwrap();

    let duo = Person::signed_in(&alice_email);
    duo.ok(cwd, &["registry", "add", second, "--name", "second"]);
    duo.ok(
        cwd,
        &["login", "--registry", "second", "--dev-email", &bob_email],
    );
    let registries = duo.ok(cwd, &["registry", "list"]).stdout;
    assert!(
        registries.contains("* local") && registries.contains("  second"),
        "adding a registry does not change the default: {registries}"
    );
    assert!(
        duo.fails(cwd, &["registry", "add", second, "--name", "again"])
            .contains("already added as \"second\"")
    );

    let both = work.path().join("both");
    fs::create_dir_all(&both).unwrap();
    duo.ok(&both, &["install", &left]);
    let elsewhere = duo.fails(&both, &["install", &right]);
    assert!(
        elsewhere.contains("was not found in the registry"),
        "registries are not searched in turn: {elsewhere}"
    );
    let bound = duo.ok(&both, &["install", &right, "--registry", "second"]);
    assert!(
        bound.stdout.contains(&format!("+ {right} 1.0.0"))
            && bound.stdout.contains(&format!("+ {inner} 1.0.0")),
        "{}",
        bound.all()
    );
    let both_toml = read(both.join("ctx.toml"));
    assert!(
        both_toml.contains("[registries]")
            && both_toml.contains("registry = \"second\"")
            && both_toml.contains(&format!("{left} = \"^1.0.0\"")),
        "{both_toml}"
    );
    let both_lock: Value = serde_json::from_str(&read(both.join("ctx.lock"))).unwrap();
    assert_eq!(both_lock["lockfileVersion"], 2);
    let from = |name: &str| {
        both_lock["packages"][name]["registry"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_ne!(from(&left), from(&right));
    assert_eq!(
        from(&inner),
        from(&right),
        "a dependency comes from the registry of the package that needs it"
    );
    let listed = duo.ok(&both, &["list"]).stdout;
    assert!(
        listed.contains("from local") && listed.contains("from second"),
        "{listed}"
    );

    // Updating one package leaves the one from the other registry alone.
    owner.ok(
        cwd,
        &[
            "publish",
            package(&sources, &left, "1.1.0", &[], "left one-one\n")
                .to_str()
                .unwrap(),
        ],
    );
    assert!(
        duo.ok(&both, &["outdated"])
            .stdout
            .contains(&format!("{left} 1.0.0 -> 1.1.0"))
    );
    let moved = duo.ok(&both, &["update", &left]).stdout;
    assert!(
        moved.contains(&format!("{left} 1.0.0 -> 1.1.0")) && !moved.contains(&right),
        "{moved}"
    );
    assert!(read(both.join("ctx.toml")).contains("registry = \"second\""));

    // The lockfile alone says where everything comes from.
    let both_checkout = work.path().join("both-checkout");
    fs::create_dir_all(&both_checkout).unwrap();
    fs::copy(both.join("ctx.toml"), both_checkout.join("ctx.toml")).unwrap();
    fs::copy(both.join("ctx.lock"), both_checkout.join("ctx.lock")).unwrap();
    duo.ok(&both_checkout, &["install", "--frozen"]);
    assert_eq!(
        read(both_checkout.join(format!(".ctx/packages/{inner}/docs/body.md"))),
        format!("{inner} one\n")
    );
    assert_eq!(
        read(both_checkout.join(format!(".ctx/packages/{left}/docs/body.md"))),
        "left one-one\n"
    );

    // Someone who never added the second registry reads it without signing in, and is
    // told how to change that.
    let solo = Person::signed_in(&alice_email);
    let unknown = work.path().join("both-unknown");
    fs::create_dir_all(&unknown).unwrap();
    fs::copy(both.join("ctx.toml"), unknown.join("ctx.toml")).unwrap();
    let hint = solo.fails(&unknown, &["install"]);
    assert!(
        hint.contains("is not one you added") && hint.contains("--name second"),
        "{hint}"
    );
    fs::copy(both.join("ctx.lock"), unknown.join("ctx.lock")).unwrap();
    let frozen_hint = solo.fails(&unknown, &["install", "--frozen"]);
    assert!(
        frozen_hint.contains("ctx login --registry second"),
        "{frozen_hint}"
    );

    // A lockfile that was made against another registry than ctx.toml names is refused.
    let rebound = work.path().join("both-rebound");
    fs::create_dir_all(&rebound).unwrap();
    fs::copy(both.join("ctx.lock"), rebound.join("ctx.lock")).unwrap();
    fs::write(
        rebound.join("ctx.toml"),
        format!(
            "[registries]\nsecond = \"{second}\"\n\n[packages]\n{left} = {{ version = \"^1.0.0\", registry = \"second\" }}\n"
        ),
    )
    .unwrap();
    assert!(
        duo.fails(&rebound, &["install", "--frozen"])
            .contains("was locked from")
    );

    // A version 1 lockfile, which names no registries, is read and rewritten.
    let legacy = work.path().join("legacy");
    fs::create_dir_all(&legacy).unwrap();
    duo.ok(&legacy, &["install", &format!("{left}@1.0.0")]);
    let mut old: Value = serde_json::from_str(&read(legacy.join("ctx.lock"))).unwrap();
    old["lockfileVersion"] = json!(1);
    old["packages"][&left]
        .as_object_mut()
        .unwrap()
        .remove("registry");
    fs::write(legacy.join("ctx.lock"), old.to_string()).unwrap();
    assert!(
        duo.ok(&legacy, &["install"])
            .stdout
            .contains("Already up to date")
    );
    let renewed: Value = serde_json::from_str(&read(legacy.join("ctx.lock"))).unwrap();
    assert_eq!(renewed["lockfileVersion"], 2);
    assert_eq!(renewed["packages"][&left]["registry"], from(&left));
    assert_eq!(renewed["packages"][&left]["version"], "1.0.0");

    // The same lockfile cannot be used with a binding to another registry either.
    let legacy_rebound = work.path().join("legacy-rebound");
    fs::create_dir_all(&legacy_rebound).unwrap();
    fs::write(legacy_rebound.join("ctx.lock"), old.to_string()).unwrap();
    fs::copy(rebound.join("ctx.toml"), legacy_rebound.join("ctx.toml")).unwrap();
    assert!(
        duo.fails(&legacy_rebound, &["install", "--frozen"])
            .contains("was locked from")
    );

    // A package stays with the registry it was installed from. Here the whole project
    // was installed from the second registry; a later update without --registry must not
    // look for it in the default one.
    let moved_dir = work.path().join("moved");
    fs::create_dir_all(&moved_dir).unwrap();
    fs::write(
        moved_dir.join("ctx.toml"),
        format!("[packages]\n{right} = \"^1.0.0\"\n"),
    )
    .unwrap();
    duo.ok(&moved_dir, &["install", "--registry", "second"]);
    assert!(
        duo.ok(&moved_dir, &["update"])
            .stdout
            .contains("Already up to date"),
        "the lockfile says where the package comes from"
    );
    duo.ok(&moved_dir, &["install"]);

    // The version on disk is not enough: without a record of the archive it came from,
    // the package is installed again.
    fs::remove_file(moved_dir.join(".ctx/packages/.ctx-state.json")).unwrap();
    let again = duo.ok(&moved_dir, &["install"]).stdout;
    assert!(
        again.contains(&format!("{right} 1.0.0 (installed again)")),
        "{again}"
    );
    assert!(
        duo.ok(&moved_dir, &["install"])
            .stdout
            .contains("Already up to date")
    );

    // In CI a token comes from the environment. CTX_TOKEN belongs to the registry the
    // command names; another registry gets its own variable and never the general one.
    let duo_credentials: Value =
        serde_json::from_str(&read(duo.config.path().join("credentials.json"))).unwrap();
    let bob_token = duo_credentials["sessions"]["second"]["id_token"]
        .as_str()
        .unwrap()
        .to_string();
    let ci = Person::new();
    ci.ok(cwd, &["registry", "add", second, "--name", "second"]);
    let ci_project = work.path().join("ci");
    fs::create_dir_all(&ci_project).unwrap();
    let named = ci.run_with(
        &ci_project,
        &["install", &right, "--registry", "second"],
        &[("CTX_TOKEN", &bob_token)],
    );
    assert!(named.ok, "{}", named.all());
    let ci_checkout = work.path().join("ci-checkout");
    fs::create_dir_all(&ci_checkout).unwrap();
    fs::copy(ci_project.join("ctx.toml"), ci_checkout.join("ctx.toml")).unwrap();
    let general_only = ci.run_with(&ci_checkout, &["install"], &[("CTX_TOKEN", &bob_token)]);
    assert!(
        !general_only.ok && general_only.stderr.contains("ctx login --registry second"),
        "CTX_TOKEN is for the default registry only: {}",
        general_only.all()
    );
    let own_variable = ci.run_with(
        &ci_checkout,
        &["install"],
        &[("CTX_TOKEN_SECOND", &bob_token)],
    );
    assert!(own_variable.ok, "{}", own_variable.all());

    // --- Looking in every registry at once -----------------------------------------------
    // Searching and showing only read, so they may look everywhere; each hit says where
    // it is. Installing never does this.
    let everywhere = duo.ok(cwd, &["search", &id.to_string()]).stdout;
    let line_of = |name: &str| {
        everywhere
            .lines()
            .find(|line| line.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{name} is missing from:\n{everywhere}"))
            .to_string()
    };
    assert!(line_of(&left).ends_with("(local)"), "{everywhere}");
    assert!(line_of(&right).ends_with("(second)"), "{everywhere}");
    let one = duo
        .ok(cwd, &["search", &id.to_string(), "--registry", "second"])
        .stdout;
    assert!(
        one.contains(&right) && !one.contains(&left) && !one.contains("(second)"),
        "{one}"
    );
    let searched: Value =
        serde_json::from_str(&duo.ok(cwd, &["search", &right, "--json"]).stdout).unwrap();
    assert_eq!(searched["packages"][0]["name"], right.as_str());
    assert_eq!(searched["packages"][0]["registry"]["name"], "second");
    assert_eq!(searched["registries"].as_array().unwrap().len(), 2);

    let shown: Value =
        serde_json::from_str(&duo.ok(cwd, &["info", &right, "--json"]).stdout).unwrap();
    assert_eq!(shown["found"], true);
    assert_eq!(shown["results"].as_array().unwrap().len(), 1);
    assert_eq!(shown["results"][0]["registry"]["name"], "second");
    let shown_version = &shown["results"][0]["versions"][0];
    assert_eq!(shown_version["version"], "1.0.0");
    assert_eq!(shown_version["dependencies"][&inner], "^1.0.0");
    assert!(
        shown_version["integrity"]
            .as_str()
            .unwrap()
            .starts_with("sha256-")
    );
    // Inside a project, a package is shown from the registry the project takes it from.
    let in_project: Value =
        serde_json::from_str(&duo.ok(&both, &["info", &left, "--json"]).stdout).unwrap();
    assert_eq!(in_project["registries"].as_array().unwrap().len(), 1);
    assert_eq!(in_project["results"][0]["registry"]["name"], "local");

    // A registry can be given by its address, also one that was never added. That one is
    // read without signing in, and cannot be signed in to before it is added.
    let by_address: Value = serde_json::from_str(
        &duo.ok(cwd, &["info", &right, "--registry", second, "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(by_address["results"][0]["registry"]["name"], "second");
    let not_added: Value = serde_json::from_str(
        &solo
            .ok(cwd, &["info", &right, "--registry", second, "--json"])
            .stdout,
    )
    .unwrap();
    assert_eq!(not_added["found"], false, "an answer, not a failure");
    // Not even the general token goes to an address that was only typed on a command.
    let with_token = solo.run_with(
        cwd,
        &["info", &right, "--registry", second, "--json"],
        &[("CTX_TOKEN", "not-a-real-token")],
    );
    let with_token: Value = serde_json::from_str(&with_token.stdout).unwrap();
    assert_eq!(with_token["registries"][0]["signedIn"], false);
    assert_eq!(not_added["registries"][0]["signedIn"], false);
    assert!(
        solo.fails(cwd, &["info", &right, "--registry", second])
            .contains("is not one you added")
    );
    assert!(
        solo.fails(
            cwd,
            &["login", "--registry", second, "--dev-email", &bob_email]
        )
        .contains("is not one you added")
    );
    // Binding a package writes a name for the registry into ctx.toml, and that name later
    // picks a token: a registry that was not added does not get to choose it.
    let unbound = tempfile::tempdir().unwrap();
    assert!(
        solo.fails(unbound.path(), &["install", &right, "--registry", second])
            .contains("is not one you added")
    );
    assert!(!unbound.path().join("ctx.toml").exists());
    assert!(
        !read(solo.config.path().join("config.json")).contains("second-registry"),
        "a registry given by its address is not saved"
    );

    // --- Fetching one package without installing it --------------------------------------
    // For a tool that places packages itself: no project file, and the dependencies of
    // the package are not followed (here `right` needs `inner`).
    let fetch = tempfile::tempdir().unwrap();
    let fetched: Value = serde_json::from_str(
        &duo.ok(
            fetch.path(),
            &[
                "download",
                &right,
                "--registry",
                second,
                "--unpack",
                "out",
                "--json",
            ],
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(fetched["version"], "1.0.0");
    assert_eq!(fetched["registry"]["name"], "second");
    assert_eq!(fetched["dependencies"][&inner], "^1.0.0");
    assert!(fetch.path().join("out/manifest.json").is_file());
    assert!(
        !fetch.path().join("ctx.toml").exists() && !fetch.path().join("ctx.lock").exists(),
        "downloading leaves no project behind"
    );
    assert!(
        duo.fails(
            fetch.path(),
            &["download", &right, "--registry", second, "--unpack", "out"]
        )
        .contains("is not empty")
    );
    duo.ok(
        fetch.path(),
        &["download", &format!("{right}@^1.0.0"), "--registry", second],
    );
    assert!(fetch.path().join(format!("{right}-1.0.0.tgz")).is_file());
    assert!(
        duo.fails(
            fetch.path(),
            &["download", &format!("{right}@^9.0.0"), "--registry", second]
        )
        .contains("matches ^9.0.0")
    );
    // Someone who cannot read the package gets nothing, and is told how to sign in.
    assert!(
        solo.fails(fetch.path(), &["download", &right, "--registry", second])
            .contains("was not found")
    );

    // --- An expired session is refreshed without a new login ---------------------------
    let credentials_path = reader.config.path().join("credentials.json");
    let mut credentials: Value = serde_json::from_str(&read(credentials_path.clone())).unwrap();
    let old_token = credentials["sessions"]["local"]["id_token"]
        .as_str()
        .unwrap()
        .to_string();
    credentials["sessions"]["local"]["expires_at"] = json!(0);
    credentials["sessions"]["local"]["id_token"] = json!("expired");
    fs::write(&credentials_path, credentials.to_string()).unwrap();
    assert!(reader.ok(cwd, &["whoami"]).stdout.contains(&reader_email));
    let refreshed: Value = serde_json::from_str(&read(credentials_path)).unwrap();
    assert_ne!(refreshed["sessions"]["local"]["id_token"], "expired");
    assert!(
        refreshed["sessions"]["local"]["expires_at"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(!old_token.is_empty());

    reader.ok(cwd, &["logout"]);
    assert!(reader.ok(cwd, &["whoami"]).stdout.contains("Not signed in"));
}
