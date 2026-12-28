<!-- SPDX-FileCopyrightText: 2026 Kirill Belousov -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Releasing Syschime

The project owner decides when to release.
**Pushing a version tag as `cyrmax` publishes a GitHub Release.**
Branch pushes and pull requests run the build without publishing anything.

If you just want to [build an Arch package](#build-an-arch-package) or [stage an installation](#stage-an-installation), you don't need a tag.
Publishing to the [AUR](#publish-to-the-aur) or [crates.io](#publish-to-cratesio) is a separate, manual step.

## Prepare a version

Use a bare version number such as `0.1.0`, without a `v` prefix or leading zeroes.
Run the commands below from the repository root unless noted otherwise.

- [ ] Review the changes since the last version against the [compatibility policy](CHANGELOG.md#compatibility-policy).
- [ ] Check that `Cargo.toml` and `Cargo.lock` agree on the new version.
- [ ] Add a `## X.Y.Z` section to `CHANGELOG.md` using that exact version number.
- [ ] Check that the configuration compatibility tests cover every released schema and the new one.

The text under the version heading becomes the GitHub release notes.
The workflow adds the download instructions.

### Check dependency licenses

You'll need Python 3.11 or newer for the notice generator.

- [ ] Fetch the locked dependencies with `cargo fetch --locked`.
- [ ] If dependencies changed, regenerate `THIRD-PARTY-NOTICES` with `python3 tools/check-notices.py`.
- [ ] Review the diff for new licensing terms and attributions.
- [ ] Verify the result with `python3 tools/check-notices.py --check`.

If the generator flags an unfamiliar license, review the terms before proceeding.
Keep the official Apache license text unchanged.
The application and its service use Apache-2.0, while the Arch recipes and their helpers use 0BSD.

### Test the release candidate

Commit the intended changes before checking the Cargo package so Cargo can verify a clean tree.

- [ ] Check that `make check` passes.
- [ ] Verify that `cargo package --locked` succeeds.
- [ ] On Arch Linux, [build the package](#build-an-arch-package) with `make arch`.
- [ ] On Arch Linux, inspect the package contents.
- [ ] Try the candidate on [physical hardware](README.md#try-it-on-your-hardware).

Before tagging, check that the intended commit is on `main` and that both CI jobs passed **on that commit**:

- [ ] `checks` passed, including the staged installation.
- [ ] `release-assets` passed, including the local, stable and `syschime-git` Arch builds.

CI builds `syschime-git` from the commit under test, not the current tip of `main`.
Only the stable Arch package goes into the GitHub release.

## Publish on GitHub

### Choose the commit

On the signing machine, switch to `main` in a clean checkout:

```sh
git switch main
```

Update the branch without creating a merge commit:

```sh
git pull --ff-only
```

Check the latest commit:

```sh
git log -1
```

Compare the commit ID with the one you checked in CI.
If `main` has moved, stop and decide which commit to release before creating a tag.

Set `version` to the version in `Cargo.toml`.
For the first release:

```sh
version=0.1.0
```

### Create the tag

Choose **one** of the two methods below.
If the tag already exists or any command fails, stop and investigate before pushing.

#### Signed tag (recommended)

If you use OpenPGP, sign with your current signing subkey and update your public certificate on GitHub when subkeys change.
You can keep the primary key offline.
Never copy private keys into GitHub Actions.

```sh
git tag -s "$version" -m "Syschime $version"
```

Check that the signature verifies with the expected key:

```sh
git verify-tag "$version"
```

A tag signature authenticates the tagged source commit, not the compiled package.
The workflow doesn't verify the owner's signing key or require signed commits.

#### Unsigned annotated tag

If you're releasing without a signature, use this command instead:

```sh
git tag --no-sign -a "$version" -m "Syschime $version"
```

### Push and check the release

For either type of tag, check which commit it points to:

```sh
git rev-parse "refs/tags/$version^{commit}"
```

If the result matches the commit you checked in CI, push just that tag:

```sh
git push --no-follow-tags origin "refs/tags/$version"
```

Watch the Actions run for the tag.
The read-only jobs validate the version, run the tests and build the assets.
A separate job checks that the tag still points to the built commit on `main` before publishing the draft.
Only `cyrmax` can trigger publication, including on a rerun.
Use GitHub rulesets to restrict who can create and delete release tags.

Download these three files from the release page into a fresh directory:

- [ ] `syschime-X.Y.Z.tar.gz`, the uploaded archive rather than GitHub's automatic source download.
- [ ] The `x86_64.pkg.tar.zst` Arch package.
- [ ] `SHA256SUMS`.

In that directory, check that both files match their published checksums:

```sh
sha256sum --check SHA256SUMS
```

Checksums help detect download errors, but a checksum from the same release isn't an independent signature.

On Arch Linux, check the package name, version and architecture:

```sh
pacman -Qip syschime-*.pkg.tar.zst
```

Inspect the files the package would install:

```sh
pacman -Qlp syschime-*.pkg.tar.zst
```

### If publication fails

Inspect the failed job and look for a draft before retrying.
The workflow stops if a release or draft already exists for the tag.
Never move a public tag or replace published assets.
If the source needs a fix, release a new version.

## Build an Arch package

On Arch Linux, install `base-devel`, Git, stable Rust with Cargo, `systemd-libs` and `dbus`.
Use an ordinary user account.

**Keep `PKGBUILD` in `packaging/arch/` and never run `makepkg -C` from the Rust project root.**
The `-C` option removes the build's `src/` directory.
If you set a custom `BUILDDIR`, use a dedicated directory, not the parent of your checkouts: the path to be deleted can resolve to `$BUILDDIR/syschime/src/`.

From the repository root, build without installing:

```sh
make arch
```

This uses the same local recipe as `makepkg` in `packaging/arch/`, including uncommitted source changes.
To rebuild an existing version after local edits, run `make arch MAKEPKG_FLAGS=-f`.

The output location follows `makepkg.conf` and defaults to `packaging/arch/`.
Use the printed path of the main package for inspection.
For example:

```sh
pacman -Qlp packaging/arch/syschime-0.1.0-1-x86_64.pkg.tar.zst
```

If you want to install it on your own machine, use `sudo pacman -U` with that path.
The separate debug package is optional.

## Stage an installation

To inspect the complete installation without writing to `/usr`, run this from the repository root:

```sh
make install DESTDIR="$PWD/target/stage"
```

With the default paths, the application files under `target/stage/` have the same layout as in the Arch package.
Build flags and debug symbol handling can change the binary itself.
For pacman to handle upgrades and removal, install the package rather than copying the staged files.

### Rust license notices

Use the notices from the Rust toolchain that built the binary.
If your distribution stores them elsewhere, set `RUST_STD_NOTICE` to the matching `COPYRIGHT-library.html` and `RUST_UNICODE_NOTICE` to `Unicode-3.0.txt`.

The official Arch container excludes `/usr/share/doc/*` when installing dependencies.
For that case, `packaging/Unicode-3.0.txt` is an unmodified copy of the toolchain's Unicode license.
Use it only if the installed Rust standard library notice identifies the same license and copyright.
If Rust changes them, review the new notice and update the copy and its checks together rather than bypassing a missing license error.

## Publish to the AUR

You'll need your own AUR account and SSH authorization.
Start from a clean checkout of the released tag and the [verified release archive](#push-and-check-the-release).
The stable recipe uses a checksum of the exact bytes you downloaded.

### Export the recipes

On Arch Linux, run the export as an ordinary user with `makepkg` installed.
From the project root, set `version` to the released version and choose a new empty directory for each export:

```sh
version=0.1.0
out=$(mktemp -d)
```

Once the directory exists, replace `/path/to` with your download directory:

```sh
bash packaging/arch/export-aur.sh "$version" "/path/to/syschime-$version.tar.gz" "$out"
```

The export creates two self-contained directories:

- `syschime` builds the versioned archive and checks its checksum.
- `syschime-git` builds the current Git source and computes its version at build time.

Each includes `PKGBUILD`, `.SRCINFO` and the 0BSD license for the recipe.
The `license=('Apache-2.0')` entry describes the application.
There is no `-bin` variant.

### Decide which recipes to update

The Git recipe follows upstream automatically.
Don't submit a `syschime-git` update just to bump `pkgver`.
When checking an unchanged Git recipe, compare it with the export from its last actual update, not the latest stable release.
See the [AUR submission guidelines](https://wiki.archlinux.org/title/AUR_submission_guidelines).

For each recipe you're updating:

- [ ] Review the differences between the export and a clean AUR checkout.
- [ ] Bring any independent AUR fixes back to the shared recipe before regenerating the export.
- [ ] Verify that a copy of the exported recipe builds in a clean directory, preferably a clean Arch chroot.
- [ ] Copy only the reviewed `PKGBUILD`, `.SRCINFO` and `LICENSE` into the AUR checkout.

### Check the files before and after pushing

Keep build products out of both the export and the AUR checkout: the comparison rejects extra files.
It compares the three packaging files locally, byte for byte.
It doesn't fetch or update either repository.
For just the stable package, run:

```sh
bash packaging/arch/compare-aur.sh --package syschime "$out" /path/to/aur/syschime
```

For the Git variant alone, use `--package syschime-git` with its matching export and checkout.
If you're updating both recipes from the same export, check both at once:

```sh
bash packaging/arch/compare-aur.sh "$out" /path/to/aur/syschime /path/to/aur/syschime-git
```

Expect `Matches:` for each checkout before pushing.
After pushing, repeat the comparison on fresh clones.

## Publish to crates.io

Use a clean checkout of the released tag and a local credential provider.
Never put tokens in the repository or release workflow.

- [ ] Check that `cargo package --locked --list` includes `LICENSE`, `NOTICE`, `THIRD-PARTY-NOTICES`, `config.toml` and the fixtures in `tests/compat/`.
- [ ] Verify that `cargo publish --locked --dry-run` succeeds.
- [ ] Get the owner's explicit authorization to publish this version.

Published versions can't be overwritten.
Only after those checks, run `cargo publish --locked`.

## Add another package format

Keep ordinary Cargo builds independent of packaging.
Build from the same reviewed source archive in a read-only job and use `make install DESTDIR=...` for the file layout.
The Arch binary isn't a portable Linux build.

Verify the version, licenses, runtime dependencies and install paths in the target environment.
Add the expected asset to the publishing job's allowlist and checksums, then exercise the full non-publishing path in CI.
