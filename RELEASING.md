<!-- SPDX-FileCopyrightText: 2026 Kirill Belousov -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Releasing Syschime

Only the project owner decides when to release. Pushing a version tag as `cyrmax` publishes a GitHub Release. The workflow also checks the actor on reruns. It does **not** publish to the AUR or crates.io. Neither agents nor CI need the owner's private keys.

## Prepare a version

1. Review the changes since the last version. Update `Cargo.toml`, `Cargo.lock`, `CHANGELOG.md` and the configuration compatibility tests together. Use a bare version such as `0.1.0`, without `v` or leading zeroes. Follow the compatibility policy in the changelog.
2. Review license and dependency changes. Run `cargo fetch --locked` and `python3 tools/check-notices.py --check` with Python 3.11 or newer. After a dependency update, run the script without `--check` and inspect the diff. Review new licensing terms rather than bypassing a failure. Keep the official Apache license text unchanged. The application and its service are Apache-2.0; the Arch packaging recipes are 0BSD.
3. Run `make check`, `cargo package --locked` and `make arch` on Arch. Check the package contents and try the release candidate on hardware. Obtain independent review and merge into `main`. Wait for both CI checks on the intended commit to pass.

## Publish on GitHub

On the signing machine, in a clean checkout, check that `HEAD` is the intended commit on `main`. For the first release:

```sh
git switch main
git pull --ff-only
version=0.1.0
git tag -s "$version" -m "Syschime $version"
git verify-tag "$version"
git push origin "refs/tags/$version"
```

A signed tag is recommended, not required. Use `git tag -a "$version" -m "Syschime $version"` instead and omit `git verify-tag` for an unsigned annotated tag. Push only the intended tag. No commit signing policy is required. With OpenPGP, keep the primary key offline if desired, sign with the current signing subkey and update the public certificate on GitHub when subkeys change. Do not copy secret keys into GitHub Actions.

A tag signature authenticates the tagged source commit, **not** the compiled package. Checksums detect corruption; a checksum downloaded from the same release is not an independent signature. The workflow does not claim to verify the owner's signing key. Limit tag creation and deletion to trusted maintainers using GitHub rulesets.

Watch the Actions run for the tag. The read-only jobs validate the version, run the checks and build the assets. The separate publishing job checks the tag and commit again before publishing the draft. Branch pushes and pull requests rehearse the build without publishing. Check the source archive, Arch package and `SHA256SUMS` on the release page. In a fresh directory, after downloading the assets:

```sh
sha256sum --check SHA256SUMS
pacman -Qip syschime-*.pkg.tar.zst
pacman -Qlp syschime-*.pkg.tar.zst
```

Do not move a public tag or replace released assets. Inspect the failed job and any draft before retrying a failed publication. If the source needs changing, release a new version.

## Arch and AUR

Use `packaging/arch/PKGBUILD` for local work. Never run `makepkg -C` from the Rust project root. With a custom `BUILDDIR`, use a dedicated build directory, **not** the parent of your source checkouts. `-C` removes the build's `src/` directory, which can resolve to `$BUILDDIR/syschime/src/`. Only run `makepkg` as an ordinary user.

The official Arch container excludes `/usr/share/doc/*` when installing dependencies. For this case `packaging/Unicode-3.0.txt` is an unmodified copy of the Rust toolchain's Unicode license. Use it only when the installed Rust standard library notice identifies the matching license and copyright. When Rust changes them, review the new notice and update the copy and its checks together. Do not bypass missing license errors.

For AUR publication, start from a clean checkout of the released tag. Download the **uploaded** `syschime-X.Y.Z.tar.gz` from the GitHub Release, not GitHub's automatic source download. The bytes determine the checksum in the stable recipe. Verify the release first. Set `version` as above and run from the project root:

```sh
out=$(mktemp -d)
bash packaging/arch/export-aur.sh "$version" \
    "/path/to/syschime-$version.tar.gz" "$out"
```

The `syschime` directory builds the versioned source with a checksum. The `syschime-git` directory builds the current Git source and computes its version at build time. There is no `-bin` package. Each directory is self-contained and includes `.SRCINFO` and the 0BSD license for the packaging files. `license=('Apache-2.0')` refers to the software, not the recipe.

Review changes against each clean AUR checkout. If the AUR contains independent fixes, bring them back to the canonical packaging source first. Never overwrite them blindly or maintain a second handwritten recipe. Verify in a clean build directory, preferably a clean Arch chroot. Keep generated build products out of the AUR checkout. After copying the reviewed files, compare both directories byte for byte:

```sh
bash packaging/arch/compare-aur.sh "$out" /path/to/aur/syschime /path/to/aur/syschime-git
```

Run the same comparison on fresh clones after pushing. The check is local: it does not fetch or update either repository. AUR publication requires the maintainer's own account and SSH authorization.

Do not submit a `syschime-git` update just to bump `pkgver`. The VCS recipe follows Git automatically. Publish changes only when the recipe itself needs updating. Compare it with the export from its last actual update, not the latest stable version. See the [AUR submission guidelines](https://wiki.archlinux.org/title/AUR_submission_guidelines).

For a single variant, use `bash packaging/arch/compare-aur.sh --package syschime "$out" /path/to/aur/syschime` or substitute `syschime-git` and its matching export and checkout.

## crates.io

Use a clean checkout of the released tag. Inspect `cargo package --locked --list`, including `LICENSE`, `NOTICE`, `THIRD-PARTY-NOTICES`, the sample config and compatibility fixtures. Run `cargo publish --locked --dry-run` before the owner explicitly authorizes `cargo publish --locked`. Published versions cannot be overwritten. Use a local credential provider; never put tokens in the repository or release workflow.

## Adding another package format

Keep ordinary Cargo builds independent of packaging. Build from the same reviewed source archive in a read-only job. Use `make install DESTDIR=...` for the file layout. Verify the version, licenses, runtime dependencies and install paths in the target environment. Add the expected asset to the publishing job's allowlist and checksums, and exercise the full non-publishing path in CI. Do not treat the Arch binary as a portable Linux build.
