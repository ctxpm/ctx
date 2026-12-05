# ctx

A package manager for **context artifacts**: versioned bundles of Markdown and YAML that
give people and AI agents the same source of truth about a project, a team or a discipline.

> **Status: early development.** Registry backend, CLI and web app work end to end against
> the Firebase emulators. Expect breaking changes.

## Why

Context is usually copied between repositories or shipped through a language package
manager it has nothing to do with. `ctx` treats a context bundle as a first-class package:

- **Typed and versioned.** Every package has a type (`project`, `discipline`, …), a semver
  version and dependencies on other packages.
- **Access per package.** A package is public or restricted to named readers and domains.
  A package you cannot read is invisible to you.
- **No runtime to install.** The CLI is a single native binary. It talks to the registry
  over HTTPS and does not need Node, npm or any other package manager.
- **Self-hostable.** The registry runs on Firebase (Storage, Firestore, Authentication, one
  Cloud Function). Nothing is tied to a particular Firebase project.

## Repository layout

| Path | Contents |
|---|---|
| `spec/` | JSON Schemas for the package manifest and the registry descriptor |
| `registry/` | Firebase backend: security rules, publish API, emulator tests |
| `crates/` | Rust CLI: `ctx-core` (library) and `ctx-cli` (the `ctx` binary) |
| `web/` | Web app for browsing packages and managing access (Svelte) |
| `actions/publish/` | GitHub Action that publishes a package from CI |
| `examples/` | Sample packages, also used as test fixtures |
| `docs/` | Design notes |

## A package

A package is a directory with a `manifest.json` at its root:

```json
{
  "schemaVersion": 1,
  "name": "team-handbook",
  "version": "1.0.0",
  "type": "team",
  "description": "How this team works",
  "dependencies": { "frontend-standards": "^1.0.0" }
}
```

Everything else in the directory is content. See [`docs/package-format.md`](docs/package-format.md).

## Installing the CLI

```sh
curl -fsSL https://raw.githubusercontent.com/ctxpm/ctx/main/install.sh | sh
```

This downloads the binary for your platform from the GitHub releases, checks its SHA-256
and puts it in `~/.local/bin`. It needs no Node, npm or other package manager. Windows
binaries are on the [releases page](https://github.com/ctxpm/ctx/releases).

## Using the CLI

```sh
ctx registry add https://registry.example.dev   # reads /.well-known/ctx-registry.json
ctx login                                        # Google sign-in in your browser

ctx install team-handbook                        # adds it to ctx.toml, writes ctx.lock
ctx install                                      # installs what ctx.toml and ctx.lock say
ctx update                                       # newest versions the ranges allow
ctx list
ctx search handbook

ctx publish ./team-handbook                      # a directory with a manifest.json
ctx access grant team-handbook ana@example.dev @example.org
ctx access trust team-handbook acme/handbook --workflow release.yml --ref refs/heads/main
```

Packages land in `.ctx/packages/<name>/`. Both the directory and the paths inside a
package that must survive an update are settings in `ctx.toml`:

```toml
[packages]
team-handbook = "^1.0.0"

[install]
dir = "layers"
preserve = [".local", "*.local.yml"]
```

### Several registries

A release build knows one registry from the start, under the name `public`. Add others
next to it; each has its own sign-in:

```sh
ctx registry add https://registry.acme.example --name acme
ctx login --registry acme
ctx registry list
ctx install house-style --registry acme          # binds the package to that registry
```

A project says where a package comes from, by address, so that a colleague or a CI job
needs no matching names of their own:

```toml
[registries]
acme = "https://registry.acme.example"

[packages]
team-handbook = "^1.0.0"                                  # the default registry
house-style = { version = "^2.0.0", registry = "acme" }
```

- A package comes from exactly one registry. Registries are never searched in turn, so a
  name that exists in two of them cannot be swapped for the other.
- The dependencies of a package are looked up in the registry the package itself came
  from. To take one from another registry, list it in `[packages]` with its registry.
- `ctx.lock` records the registry of every package; `ctx install --frozen` needs nothing
  else. A lockfile written by 0.2 is read and updated on the next `ctx install`; 0.2 does
  not read a lockfile written by 0.3.
- `ctx search` and `ctx info <package>` only read, so they look in every registry you
  added and say where each hit is. `--registry` narrows them to one. Inside a project,
  `ctx info` shows a package from the registry the project takes it from. Both take
  `--json` for scripts; `ctx info --json` answers `"found": false` instead of failing.
- `--registry` takes the name you gave a registry or its address. An address you never
  added is read without signing in, and `ctx install <package> --registry` refuses it:
  add the registry first.
- `ctx download <package>[@<range>]` fetches one package from one registry and checks
  its checksum, without a project and without its dependencies: as an archive, or
  unpacked with `--unpack <dir>`. It asks the registry given with `--registry`, else the
  default one, also inside a project. It is meant for tools that place packages themselves.
- A package stays with the registry it was installed from: a later `ctx update` looks
  there, also when your default registry has changed since. To move the packages a project
  does not bind, run `ctx install --registry <name>`.
- A registry that `ctx.toml` names and you did not add is read without signing in, which
  shows its public packages only.
- In CI, `CTX_TOKEN` is sent to one registry only: the one given with `--registry`, else
  the default. Give a token for another registry as `CTX_TOKEN_<NAME>`, with the name from
  `[registries]` in upper case and `-` written as `_`: `CTX_TOKEN_ACME`.
- `ctx` keeps a `.ctx-state.json` next to the installed packages, with the checksum of the
  archive each one came from. A package without that record is installed again once.
- `ctx registry remove public` takes the built-in registry out, for machines that may only
  use a registry of your own. `ctx registry add <its address>` brings it back.

To publish from GitHub Actions without a stored secret, see
[`docs/publishing-from-ci.md`](docs/publishing-from-ci.md).

## Development

Needs Rust (stable), Node 24, Java 21+ (for the Firebase emulators) and the Firebase CLI.

```sh
cargo test                               # CLI and core unit tests

cd registry/functions && npm install
npm test                                 # registry: typecheck, unit, rules and API tests

./scripts/e2e.sh                         # the ctx binary against the emulators
```

The web app reads its whole configuration from `/.well-known/ctx-registry.json` at
runtime. `npm run dev` in `web/` serves the descriptor of the local emulators, so start
those first (`firebase emulators:start --project demo-ctx` in `registry/`).

To run your own registry, see [`registry/README.md`](registry/README.md).

Every test that needs a registry runs against the emulators under the throwaway project
id `demo-ctx`; nothing touches a real Firebase project.

## License

[Apache-2.0](LICENSE)
