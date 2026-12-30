# Automations

This document describes the project's automations, where they live, and what they enforce.

## Local automations (Git hooks)

Git hooks are configured through `core.hooksPath`, pointing to `.githooks/`. Run `./setup-hooks.sh` once from the repository root to enable them.

| Hook file | Trigger | What it does |
|---|---|---|
| `.githooks/commit-msg` | `git commit` | Validates that the first line of the commit message follows [Conventional Commits](https://www.conventionalcommits.org/), using the format `type[(scope)][!]: description`. |

The local hook is a convenience for immediate feedback. The CI workflow also checks pull request titles so that the convention is validated for contributions made without the local hooks.

## Development environment

The repository includes two complementary ways to obtain the Rust toolchain:

| File | Tool | What it does |
|---|---|---|
| `mise.toml` | Mise | Pins the Rust version for local development and CI. |
| `flake.nix` | Nix | Provides a reproducible development shell with the Rust toolchain and the native PipeWire, ALSA, and GUI libraries; it reads the Rust version from `mise.toml`. |
| `.envrc` | direnv | Enters the Nix development shell automatically after `direnv allow`. |

The Nix shell prepends the Mise shims to `PATH`, so both tools use the same pinned version when both are installed.

## Continuous integration

All GitHub Actions workflows live in `.github/workflows/`. Rust is pinned to the version declared in `mise.toml`, and the `dtolnay/rust-toolchain` pins in the workflows match it.

### `ci.yml` — Core CI

**Trigger:** every push to `main` and every pull request. New commits to a branch cancel the previous run. The workflow can also be dispatched manually.

| Job | Tool | What it checks |
|---|---|---|
| PR title | shell | Pull request titles follow Conventional Commits. |
| Format | `cargo fmt --all -- --check` | Rust code is formatted with rustfmt. |
| Clippy | `cargo clippy --locked --all-targets --all-features -- -D warnings` | No Clippy warnings are present. |
| Test | `cargo test --all --locked` | Unit, integration, and documentation tests pass. |
| Docs | `RUSTDOCFLAGS="-D warnings" cargo doc --locked --all-features --no-deps` | Documentation builds without warnings. |
| Unused dependencies | `cargo machete` | No unused dependencies are declared. |

The Clippy, Test, and Docs jobs install the native libraries required by PipeWire, ALSA, bindgen, Vulkan, X11, and Wayland before running.

### `security.yml` — Security and license audit

**Trigger:** pushes and pull requests to `main`, plus a weekly scheduled run. The workflow can also be dispatched manually.

| Job | Tool | What it checks |
|---|---|---|
| cargo-deny | `cargo-deny` | Advisories, license compatibility, dependency bans, and registry/source policy. |

The policy is configured in `deny.toml`, including the allowed licenses and the clarification for the project's own license. `multiple-versions = "warn"` because Iced and its GUI dependency tree legitimately contain multiple versions of several crates.

### `binary-baseline.yml` — Baseline recording

**Trigger:** pushes to `main`.

The workflow builds the release profile, records executable sizes, and stores the result in the GitHub Actions cache. This baseline is made available to `binary-check.yml` for pull requests.

### `binary-check.yml` — Binary size report

**Trigger:** pull requests targeting `main`. It can also be dispatched manually with a `pr-number` input.

The workflow builds the release profile, records executable sizes and a `cargo-bloat` breakdown, compares the sizes with the latest baseline, and posts a report to the pull request. It fails when a matching binary grows by more than 10%. New binaries and missing baselines are reported as warnings rather than failures.

The threshold is configured as `SIZE_THRESHOLD` in the workflow and is currently 10%.

Both workflows operate on the executable targets produced by `cargo build --release`.

## Releases

The release workflows use Conventional Commits and a release pull request to separate version changes from publishing.

### `release-pr.yml` — Release pull request

**Trigger:** after the `Release` workflow completes successfully on `main` (`workflow_run`).

The workflow:

1. Resolves the package to release. The `PACKAGE` environment variable selects it explicitly; otherwise the sole workspace package or the workspace root package is used.
2. Computes the next version with `git cliff --bumped-version`, which follows Conventional Commits and includes `BREAKING CHANGE` footers.
3. Skips the release when the computed version is not newer than the current version. `chore`, `docs`, `ci`, `test`, `style`, and `build` commits do not trigger a release.
4. Bumps the package version with `cargo set-version`.
5. Regenerates `CHANGELOG.md` with `git-cliff` using `cliff.toml`.
6. Opens or updates a `release/auto` pull request with the commit message `chore: release`.
7. Dispatches `ci.yml`, `binary-check.yml`, and `security.yml` on the `release/auto` branch so the release pull request receives the same checks as a normal pull request.

The release pull request is created with `GITHUB_TOKEN`, which does not trigger `pull_request` workflows on its own. The dispatch in step 7 therefore runs the checks against the PR's head commit; it requires the `actions: write` permission.

### `release.yml` — GitHub release and packages

**Trigger:** every push to `main`.

The workflow publishes the version currently in `Cargo.toml` when `CHANGELOG.md` contains an entry for it and no `v<version>` tag exists. It is independent of the merge style and idempotent: once the tag exists, later pushes do nothing, and the tag is only created when the release is published.

The workflow:

1. Resolves the package name and version from `cargo metadata`.
2. Runs the test suite with `cargo test --workspace --locked`.
3. Builds the selected package's release binary with `cargo build --release --locked`.
4. Strips the binary and builds the `.deb` and `.rpm` packages.
5. Packages the Nix recipe as `midi-does-<version>-nix.tar.gz`, containing a complete source snapshot plus the flake (`flake.nix`, `flake.lock`, `mise.toml`, `Cargo.toml`, `Cargo.lock`, `src/`, `data/`, `assets/`) inside `midi-does-<version>/`.
6. Extracts the latest changelog section as release notes.
7. Creates the GitHub release and attaches the binaries and packages. The release action creates the tag at the pushed commit.

Each release contains:

| Artifact | Purpose |
|---|---|
| `midi-does` | Raw Linux release binary. |
| `*.deb` | Debian/Ubuntu package with the binary, desktop entry, and icons. |
| `*.rpm` | RPM package with the binary, desktop entry, and icons. |
| `midi-does-<version>-nix.tar.gz` | Nix recipe containing a complete source snapshot plus the flake (`flake.nix`, `flake.lock`, `mise.toml`, `Cargo.toml`, `Cargo.lock`, `src/`, `data/`, `assets/`) inside `midi-does-<version>/`. |

The Nix recipe builds the package from source via `nix build` or `nix run .#default` against `packages.<system>.default`. Extract the tarball before building:

```sh
tar -xzf midi-does-<version>-nix.tar.gz
cd midi-does-<version>
nix build
nix run .#default
```

## Configuration files

| File | Purpose |
|---|---|
| `deny.toml` | `cargo-deny` advisory, license, dependency, and source policy. |
| `cliff.toml` | `git-cliff` changelog format, commit groups, bump rules, and tag pattern. |
| `.githooks/commit-msg` | Local Conventional Commits validation. |
| `setup-hooks.sh` | Enables the repository's Git hooks. |
| `Cargo.toml` | Package metadata, Rust dependencies, and packaging configuration. |
| `Cargo.lock` | Reproducible dependency resolution for the application. |
| `flake.nix` | Nix package and development shell. |
| `mise.toml` | Pinned Rust toolchain version. |
