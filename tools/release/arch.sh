#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Kirill Belousov
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

# Run inside the Arch container, from a writable checkout, as the build user.
assets=${1:?expected an absolute asset directory}
version=${2:?expected the release version}
staged_manifest=${3:?expected the staged installation manifest}
pacman_cache=${4:?expected the private pacman cache from the package installation}
(( EUID != 0 ))
[[ $(uname -m) == x86_64 ]]
rust_sysroot=$(rustc --print sysroot)
toolchain_copyright="$rust_sysroot/share/licenses/rust/COPYRIGHT-library.html.rustc"
toolchain_unicode=/usr/share/doc/rustc/licenses/Unicode-3.0.txt

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/local" "$work/stable" "$work/git"

cached_unicode() {
  local cache=$1 member=$2 installed archive metadata match=
  installed=$(pacman -Q rust)
  for archive in "$cache"/rust-*.pkg.tar.zst; do
    [[ -f $archive && ! -L $archive ]] || continue
    metadata=$(pacman -Qp -- "$archive")
    [[ $metadata == "$installed" && $metadata == 'rust '* ]] || continue
    if [[ -n $match ]]; then
      printf 'Multiple pacman archives match %s\n' "$installed" >&2
      return 1
    fi
    match=$archive
  done
  if [[ -z $match ]]; then
    printf 'No archive for installed %s in the pacman transaction cache: %s\n' "$installed" "$cache" >&2
    return 1
  fi
  printf 'Installed Unicode license absent; verifying against the pacman archive for %s\n' "$installed" >&2
  bsdtar -xOf "$match" "$member"
}

if [[ ! -e $toolchain_unicode && ! -L $toolchain_unicode ]]; then
  cached_unicode "$pacman_cache" "${toolchain_unicode#/}" > "$work/Unicode-3.0.txt"
  test -s "$work/Unicode-3.0.txt"
  toolchain_unicode="$work/Unicode-3.0.txt"
fi

inspect_package() {
  local directory=$1 name=$2 package
  local -n result=$3
  local packages=("$directory"/syschime-"$version"-*-x86_64.pkg.tar.zst)
  if [[ $name == syschime-git ]]; then
    packages=("$directory"/syschime-git-[0-9]*-x86_64.pkg.tar.zst)
  fi
  if [[ ${#packages[@]} != 1 || ! -f ${packages[0]} ]]; then
    printf 'Expected one %s x86_64 package in %s\n' "$name" "$directory" >&2
    return 1
  fi
  package=${packages[0]}
  bsdtar -xOf "$package" .PKGINFO > "$work/pkginfo"
  grep -Fx "pkgname = $name" "$work/pkginfo" >&2
  grep -Fx 'arch = x86_64' "$work/pkginfo" >&2
  if [[ $name == syschime-git ]]; then
    grep -Fx 'provides = syschime' "$work/pkginfo" >&2
    grep -Fx 'conflict = syschime' "$work/pkginfo" >&2
    grep -Ex "pkgver = (0|[0-9]+[.][0-9]+[.][0-9]+)[.]r[0-9]+[.]g${commit:0:7}[0-9a-f]*-[0-9.]+" "$work/pkginfo" >&2
  fi
  mkdir "$directory/unpacked"
  bsdtar -xpf "$package" -C "$directory/unpacked"
  bash tools/release/install-manifest.sh "$directory/unpacked" \
    "$toolchain_copyright" "$toolchain_unicode" --package > "$work/install-manifest"
  diff -u "$staged_manifest" "$work/install-manifest" >&2
  printf 'Verified Arch package: %s\n' "$package"
  result=$package
}

bash packaging/arch/test-packaging.sh
PKGDEST="$work/local" make arch
inspect_package "$work/local" syschime main_package

source_archive="syschime-$version.tar.gz"
recipes="$work/recipes"
bash packaging/arch/export-aur.sh "$version" "$assets/$source_archive" "$recipes"
for recipe in syschime syschime-git; do
  for file in .SRCINFO LICENSE PKGBUILD; do
    test -s "$recipes/$recipe/$file"
  done
  (cd "$recipes/$recipe"; makepkg --printsrcinfo) | cmp "$recipes/$recipe/.SRCINFO" -
done
if ! namcap "$recipes/syschime/PKGBUILD" "$recipes/syschime-git/PKGBUILD"; then
  printf '%s\n' 'namcap reported problems in the exported recipes (advisory).' >&2
fi

# Prevent fallback to a remote source download. Cargo still fetches locked dependencies.
config="$work/makepkg.conf"
cat > "$config" <<'EOF'
source /etc/makepkg.conf
for dropin in /etc/makepkg.conf.d/*.conf; do
  [[ ! -f $dropin ]] || source "$dropin"
done
unset dropin
DLAGENTS=()
EOF
(
  cd "$recipes/syschime"
  cp "$assets/$source_archive" .
  PKGDEST="$work/stable" SRCDEST="$PWD" makepkg --config "$config" --cleanbuild --clean --noconfirm
)
inspect_package "$work/stable" syschime main_package
if ! namcap "$main_package"; then
  printf '%s\n' 'namcap reported problems in the stable package (advisory).' >&2
fi

# Exercise the unmodified VCS recipe against this checkout, even for a detached
# PR merge commit. Never fall back to the public repository's default branch.
commit=$(git rev-parse HEAD)
(
  export GIT_ALLOW_PROTOCOL=file GIT_CONFIG_COUNT=1
  export GIT_CONFIG_KEY_0="url.file://$PWD.insteadOf"
  export GIT_CONFIG_VALUE_0=https://github.com/cyrmax/syschime.git
  cd "$recipes/syschime-git"
  PKGDEST="$work/git" SRCDEST="$PWD" BUILDDIR="$PWD" makepkg --config "$config" --cleanbuild --noconfirm
  actual=$(git -C src/syschime rev-parse HEAD)
  if [[ $actual != "$commit" ]]; then
    printf 'Expected syschime-git commit %s, built %s\n' "$commit" "$actual" >&2
    exit 1
  fi
)
inspect_package "$work/git" syschime-git git_package

cp "$main_package" "$assets/"
(
  cd "$assets"
  sha256sum -- "$source_archive" "${main_package##*/}" > SHA256SUMS
)
