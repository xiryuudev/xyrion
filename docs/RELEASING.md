# Releasing Xyrion

This document describes how Xyrion is built, tagged, published, and updated: the GitHub Actions workflows, the release channels, the assets attached to each release, how the in-app updater selects and installs a release, and how to install a nightly or tagged build locally for testing.

The workflows live in `.github/workflows/`; packaging is implemented in `scripts/package-release.sh`.

---

## 1. Workflows at a glance

| Workflow | File | Triggers | What it does |
|---|---|---|---|
| **CI** | `.github/workflows/ci.yml` | `pull_request`, `workflow_dispatch` | Format check, clippy, tests. No release or upload. |
| **Release and Nightly** | `.github/workflows/release.yml` | Push to `main`, push of a `dev/*` branch, push of a `v*` tag, `workflow_dispatch` | Format check, tests, release build, Linux packaging, upload workflow artifacts, publish/update the GitHub release (not for `dev/*`). |

Both run on `ubuntu-22.04` with the same system build dependencies (clang, cmake, pkg-config, ALSA, Wayland, X11, xkbcommon headers) and Rust stable.

### CI (`.github/workflows/ci.yml`)

On every pull request (and manual dispatch):

1. `cargo fmt --all -- --check`
2. `cargo clippy --all-targets -- -A warnings` (warnings allowed; useful signal, not a gate)
3. `cargo test --all-targets`

CI never builds release packages, touches releases, or needs repository write permissions (`contents: read`).

### Release and Nightly (`.github/workflows/release.yml`)

`permissions: contents: write`, concurrency group `release-${{ github.ref }}` with `cancel-in-progress: false` (a tag release and a main nightly do not cancel each other). Steps:

1. Check out the full history (`fetch-depth: 0`).
2. Install Linux build dependencies.
3. Install Rust stable with `rustfmt`.
4. **Compute release metadata** — version, tag, prerelease flag, title, notes (see [Channel mapping](#2-channel-mapping)).
5. `cargo fmt --all -- --check`
6. `cargo test --all-targets` with `XYRION_BUILD_VERSION` set to the computed build version.
7. `cargo build --release` with `XYRION_BUILD_VERSION` and `XYRION_GIT_SHA` set (the binary bakes them in via `option_env!`; see `xyrion::version()` / `xyrion::git_sha()` in `src/lib.rs`).
8. `bash scripts/package-release.sh` with `XYRION_BUILD_VERSION` and the Cargo `VERSION` exported.
9. Upload `dist/*` as the workflow artifact `xyrion-linux-<build_version>` (`if-no-files-found: error`).
10. Publish with the `gh` CLI (see below).

The publish step behaves as follows:

- For `nightly`: if a release named `nightly` exists, it is deleted with `gh release delete nightly --yes --cleanup-tag`; a fresh prerelease is then created at the current `GITHUB_SHA`. The `nightly` tag is therefore a **moving tag** that points at the latest successful `main` build.
- For any other tag: if a release for that tag already exists (for example a re-run), assets are uploaded with `--clobber` and the title/notes/prerelease flag are edited; otherwise the release is created at `GITHUB_SHA`.
- Release notes are generated from the tag/commit and list the attached Linux packages.

---

## 2. Channel mapping

The workflow decides the release identity from the Git ref:

| Trigger / ref | Release tag | Version baked into the binary | GitHub release | Notes |
|---|---|---|---|---|
| Push to `main` (or `workflow_dispatch` on `main`) | `nightly` | `<Cargo.toml version>-nightly.<GITHUB_RUN_NUMBER>` (e.g. `0.2.0-nightly.123`) | Title `Xyrion Nightly`, **prerelease**, moving `nightly` tag | Replaces the previous `nightly` release and assets. |
| Push to `dev/*` (or `workflow_dispatch` on such a branch) | none (no release) | `<Cargo.toml version>-dev.<GITHUB_RUN_NUMBER>` | **not published** | Development builds for testing branches: tests + release build + packaging run and `dist/*` is uploaded as the workflow artifact `xyrion-linux-<build_version>`; the publish step is skipped and no tag/release is touched. |
| Tag `vX.Y.Z-alpha.N` | `vX.Y.Z-alpha.N` | `X.Y.Z-alpha.N` | Title `Xyrion X.Y.Z-alpha.N`, **prerelease** | Tag without the leading `v`. |
| Tag `vX.Y.Z-beta.N` | `vX.Y.Z-beta.N` | `X.Y.Z-beta.N` | Title `Xyrion X.Y.Z-beta.N`, **prerelease** | Same. |
| Tag `vX.Y.Z-rc.N` | `vX.Y.Z-rc.N` | `X.Y.Z-rc.N` | Title `Xyrion X.Y.Z-rc.N`, **prerelease** | Same. |
| Tag `vX.Y.Z` | `vX.Y.Z` | `X.Y.Z` | Title `Xyrion X.Y.Z`, **stable** | Final release. |

Important details:

- **Prerelease detection is literal.** The workflow marks a tag as a prerelease only when its name contains `-alpha.`, `-beta.`, or `-rc.`. A tag like `v0.2.0-nightly.1` would be published as a *stable* release — do not push such tags; nightly builds are produced automatically from `main`.
- **`Cargo.toml` is the source of the nightly base version.** `VERSION` is read from the first `version = "..."` line in `Cargo.toml`; the nightly suffix is `${VERSION}-nightly.${GITHUB_RUN_NUMBER}`. For tag releases, the tag (minus `v`) is authoritative for the artifact/version string — keep `Cargo.toml` and the tag in sync (see [Tagging a release](#4-tagging-a-release)).
- **`workflow_dispatch`** computes metadata the same way: dispatching on a branch builds a nightly; dispatching on a tag builds that tag's release.
- The running app's version string comes from `XYRION_BUILD_VERSION` (compile-time, set only in CI); local builds fall back to `Cargo.toml` (`0.2.0`). `XYRION_GIT_SHA` is baked in from `github.sha` and is empty for local builds. The full version and short SHA are shown in **Settings → Updates**.

---

## 3. Release assets

`scripts/package-release.sh` expects `target/release/xyrion` to exist (run `cargo build --release` first). It writes to `dist/` (git-ignored):

| Asset | Contents / purpose |
|---|---|
| `xyrion-linux-x86_64.tar.gz` | Portable binary: `xyrion-linux-x86_64/xyrion`, `LICENSE`, `README.md`. **This is the asset the in-app updater downloads.** |
| `Xyrion-x86_64.AppImage` | Single-file AppImage built from a small `AppDir` (binary, `.desktop`, SVG icon). `appimagetool` is downloaded by the packaging script at build time. |
| `xyrion-linux-amd64.deb` | Debian package `xyrion` (`amd64`), installing `/usr/bin/xyrion`, desktop entry, icon and docs. `Depends: libc6 (>= 2.35), libasound2 | libasound2t64, libstdc++6, libgcc-s1`; `Recommends: wireplumber | pipewire-pulse, piper-tts, ffmpeg, wl-clipboard`. |
| `SHA256SUMS` | `sha256sum` lines for the three files above, generated inside `dist/`. |

Additional packaging details:

- Debian versions sort prereleases before the final release: `-` in the build version is rewritten to `~` for the `.deb` control file (e.g. `0.2.0-nightly.123` → `0.2.0~nightly.123`, `0.2.0-rc.1` → `0.2.0~rc.1`).
- The AppImage and `.deb` contain only the binary, desktop entry, and icon — **not** the Whisper/Piper models or voices. Users still download models via `install.sh` or the in-app voice downloads; both packages require host ALSA/PipeWire libraries at runtime.
- Assets are built on Ubuntu 22.04 (glibc 2.35), so they run on distributions with glibc ≥ 2.35 (Ubuntu 22.04+, Debian 12+, Fedora 36+, etc.).
- To package locally: `cargo build --release && bash scripts/package-release.sh`. Set `XYRION_BUILD_VERSION` to override the version string (for example `XYRION_BUILD_VERSION=0.2.0-rc.1 bash scripts/package-release.sh`). Local packaging needs `curl`, `tar`, `dpkg-deb`, `sha256sum`, and a working AppImage tool download.

---

## 4. Tagging a release

1. **Bump versions.** Update `version` in `Cargo.toml` and the `**Version:**` line in `README.md`; commit the refreshed `Cargo.lock` if cargo changed it. (The workflow reads the first `version = "..."` line in `Cargo.toml`; it does not verify the tag against it, so they must be bumped by hand.)
2. **Commit on `main`** and let CI pass.
3. **Create and push the tag:**

   ```bash
   git tag -a v0.2.0 -m "Xyrion 0.2.0"
   git push origin v0.2.0
   ```

   Prereleases use `v0.2.0-alpha.1`, `v0.2.0-beta.1`, or `v0.2.0-rc.1`.
4. **Watch the "Release and Nightly" workflow.** It re-runs fmt and tests, builds with the tag-derived version, packages the assets, and publishes the release.
5. **Verify:** the release lists the four assets; download `SHA256SUMS` and check a package:

   ```bash
   gh release download v0.2.0 --repo xiryuudev/xyrion \
     --pattern 'xyrion-linux-x86_64.tar.gz' --pattern 'SHA256SUMS' --dir /tmp/xyrion-check
   (cd /tmp/xyrion-check && sha256sum -c SHA256SUMS --ignore-missing)
   ```

   `--ignore-missing` is needed because `SHA256SUMS` also lists the AppImage and `.deb`, which are not downloaded by these patterns.
6. Optionally verify the in-app updater: install the previous version, open **Settings → Updates**, pick the matching channel, **Check now**, then **Install & restart**.

Nightly releases need no tagging: push (or merge) to `main` and the workflow replaces the `nightly` prerelease. Because the `nightly` tag is deleted and recreated, local clones that fetched it need `git fetch --tags --force`.

### Testing a development branch (`dev/*`)

Push a `dev/*` branch (or open a PR from it). The release workflow builds and packages everything but **skips publishing**, so `main` and the `nightly` release stay untouched. Download the CI-built artifacts from the run:

```bash
RUN=$(gh run list --workflow release.yml --branch dev/v0.2 --limit 1 --json databaseId --jq '.[0].databaseId')
gh run watch "$RUN" --exit-status
mkdir -p /tmp/xyrion-dev && gh run download "$RUN" -D /tmp/xyrion-dev
DIST=$(find /tmp/xyrion-dev -name 'xyrion-linux-x86_64.tar.gz' -printf '%h\n' | head -1)
(cd "$DIST" && sha256sum -c SHA256SUMS --ignore-missing)
tar -xzf "$DIST/xyrion-linux-x86_64.tar.gz" -C /tmp/xyrion-dev
install -Dm755 /tmp/xyrion-dev/xyrion-linux-x86_64/xyrion ~/.local/bin/xyrion
```

(`gh run download` needs the `gh` CLI authenticated against `xiryuudev/xyrion`; artifacts are also listed on the run's page for browser download.) Once the branch is green locally/CI, merge it into `main` or tag a release as usual.

---

## 5. How the in-app updater works

Backend implementation: `src/backend/update.rs`; UI: **Settings → Updates** (`src/ui/settings.rs`).

- **Source of truth:** GitHub Releases of `xiryuudev/xyrion`, fetched with the GitHub REST API (`https://api.github.com/repos/xiryuudev/xyrion/releases?per_page=100`, with a `User-Agent`). No token is used; public API rate limits apply.
- **Channels and release selection** (`updates.channel`):

  | Channel | Releases considered | Selection |
  |---|---|---|
  | `stable` (default) | stable (`vX.Y.Z`) | newest semver |
  | `rc` | stable, `-rc.N` | newest semver |
  | `beta` | stable, `-rc.N`, `-beta.N` | newest semver |
  | `alpha` | stable, `-rc.N`, `-beta.N`, `-alpha.N` | newest semver |
  | `nightly` | `nightly` only | the `nightly` release when its version differs from the running build, or its `target_commitish` differs from the running binary's baked-in git SHA |

  Version comparison uses semver; a prerelease is only offered when it is newer than what is selected. The current version is `xyrion::version()`, and the short git SHA (from `XYRION_GIT_SHA`) identifies the exact nightly commit.
- **When checks run:** at startup and every `updates.check_interval_hours` (default 6) while the app is idle when `updates.auto_check` is true (default), plus manually via **Check now**.
- **Install & restart:**
  1. Download the selected release's `xyrion-linux-x86_64.tar.gz` to `~/.local/share/xyrion/updates/` (marked `updating` while in progress).
  2. Download `SHA256SUMS` from the same release and verify the tarball's SHA-256.
  3. Extract `xyrion` from the archive (tar + gzip), `chmod 0755`, and atomically rename it over the currently running executable (`std::env::current_exe()`).
  4. Re-exec the new binary on Unix with the same command-line arguments. The process image is replaced; the UI restarts.
  5. Any failure (network, missing asset, checksum mismatch, extraction, permission denied) sets the update error shown in Settings and as a toast; the running binary is left untouched.
- **Permissions:** the updater must be able to write the directory holding the running binary. This is the normal case for `~/.local/bin/xyrion` (`install.sh`) and for the portable tarball extracted into a user-owned directory. A system-wide `.deb` install (`/usr/bin/xyrion`) or a read-only location cannot be self-updated; update with your package manager or reinstall the package. For the AppImage, replace the `.AppImage` file with the newly downloaded one rather than relying on self-replacement.
- **Network & privacy:** checks send unauthenticated requests to `api.github.com`; installing downloads from `github.com` / `objects.githubusercontent.com`. Nothing else is reported. Set `updates.auto_check = false` to disable automatic checks; manual checks still work.

---

## 6. Installing a nightly or tagged build locally

Nightly builds are published as the `nightly` prerelease (moving tag) with version `0.2.0-nightly.<run>`. Replace `nightly` with a tag such as `v0.2.0-rc.1` to fetch a tagged build.

### With the GitHub CLI

```bash
mkdir -p /tmp/xyrion-nightly && cd /tmp/xyrion-nightly
gh release download nightly --repo xiryuudev/xyrion \
  --pattern 'xyrion-linux-x86_64.tar.gz' --pattern 'SHA256SUMS' --clobber
sha256sum -c SHA256SUMS --ignore-missing
tar -xzf xyrion-linux-x86_64.tar.gz
install -Dm755 xyrion-linux-x86_64/xyrion ~/.local/bin/xyrion
```

### With curl

```bash
mkdir -p /tmp/xyrion-nightly && cd /tmp/xyrion-nightly
BASE="https://github.com/xiryuudev/xyrion/releases/download/nightly"
curl -fLO "$BASE/xyrion-linux-x86_64.tar.gz"
curl -fLO "$BASE/SHA256SUMS"
sha256sum -c SHA256SUMS --ignore-missing
tar -xzf xyrion-linux-x86_64.tar.gz
install -Dm755 xyrion-linux-x86_64/xyrion ~/.local/bin/xyrion
```

Notes:

- `sha256sum -c SHA256SUMS --ignore-missing` verifies whichever listed assets you downloaded; the other lines are skipped. To check only the tarball without `--ignore-missing`: `grep 'xyrion-linux-x86_64.tar.gz' SHA256SUMS | sha256sum -c -`.
- `install -Dm755` overwrites `~/.local/bin/xyrion`; quit Xyrion first if it is running. Keep a copy of the previous binary if you want to roll back manually.
- The tarball contains no models. Reuse the models already installed under `~/.local/share/xyrion/models/`, or run `./install.sh` (which reuses existing models) for a source build.
- `xyrion --version` prints the compiled package version; for nightly builds the full `0.2.0-nightly.<run>` version and commit are shown in **Settings → Updates** (and in the release metadata).
- To try a different build without changing your installed binary, extract the tarball elsewhere and run `./xyrion` from that directory.

### Testing the installer itself

`install.sh` builds and installs from a checkout (see README → Installation). Nightly/release assets are the faster path when you only want to run a specific build.

### Portable whisper builds (why `GGML_NATIVE=OFF`)

`whisper-rs-sys` forwards `GGML_*` environment variables into `whisper.cpp`'s CMake. By default `whisper.cpp` sets `GGML_NATIVE=ON`, which compiles with `-march=native`; a CI binary built on an AVX-512 runner then crashes with `SIGILL` on CPUs that lack those instructions (for example AMD Ryzen desktops, which top out at AVX2). The repository therefore sets `GGML_NATIVE=OFF` in `.cargo/config.toml` and in both workflows. The resulting whisper/ggml code uses the portable AVX2/FMA/F16C baseline (AVX-512 kernels stay off), so CI artifacts run on any modern x86_64 CPU; older CPUs without AVX2 are not supported by the prebuilt artifacts (building from source on that machine with `GGML_NATIVE=OFF GGML_AVX2=OFF ...` or native settings works instead).
