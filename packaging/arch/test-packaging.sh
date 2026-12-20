#!/usr/bin/env bash
# SPDX-License-Identifier: 0BSD
# SPDX-FileCopyrightText: 2026 Kirill Belousov
set -euo pipefail

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export LC_ALL=C

expect_failure() {
  if "$@"; then
    printf 'Expected failure from: %s\n' "$*" >&2
    exit 1
  fi
}

mkdir -- "$work/sources"
archive=$work/sources/syschime-0.1.0.tar.gz
stable=$work/export/syschime
vcs=$work/export/syschime-git
srcdir=$work/upstream
repo=$srcdir/syschime
git init --quiet --template= "$repo"
printf '[package]\nname = "syschime"\nversion = "0.1.0"\n' > "$repo/Cargo.toml"
git -C "$repo" add Cargo.toml
git -C "$repo" -c user.name=Tester -c user.email=test@example.invalid -c commit.gpgsign=false \
  commit --quiet -m fixture
commit=$(git -C "$repo" rev-parse --short=7 HEAD)
git -C "$repo" archive --format=tar --prefix=syschime-0.1.0/ HEAD | gzip -n > "$archive"

_extra_makedepends=unwanted bash "$here/export-aur.sh" 0.1.0 "$archive" "$work/export"
bash "$here/export-aur.sh" 0.1.0 "$archive" "$work/repeat"
diff -ru -- "$work/export" "$work/repeat"
grep -Fx $'\tsource = https://github.com/cyrmax/syschime/releases/download/0.1.0/syschime-0.1.0.tar.gz' "$stable/.SRCINFO"
grep -Fx $'\tpkgver = '"0.1.0.r0.g$commit" "$vcs/.SRCINFO"
grep -Fx $'\tsource = syschime::git+https://github.com/cyrmax/syschime.git' "$vcs/.SRCINFO"
[[ $(grep -F 'makedepends = ' "$stable/.SRCINFO") == $'\tmakedepends = cargo\n\tmakedepends = pkgconf' ]]
grep -Fx $'\tmakedepends = git' "$vcs/.SRCINFO"
expect_failure bash "$here/export-aur.sh" 0.1.0 "$archive" "$work/export"
diff -ru -- "$work/export" "$work/repeat"
expect_failure bash "$here/export-aur.sh" 0.1.1 "$archive" "$work/invalid"
[[ ! -e $work/invalid ]]
mkdir -- "$work/broken-renderer"
cp -- "$here/export-aur.sh" "$work/broken-renderer/"
sed '/^# END LOCAL$/d' "$here/PKGBUILD" > "$work/broken-renderer/PKGBUILD"
expect_failure bash "$work/broken-renderer/export-aur.sh" 0.1.0 "$archive" "$work/invalid"
[[ ! -e $work/invalid ]]

verify_stable() {
  makepkg -D "$stable" --verifysource --nodeps "BUILDDIR=$work/verify" "PKGDEST=$work" "SRCDEST=$work/sources"
}
verify_stable
cp -- "$archive" "$work/pristine.tar.gz"
printf 'tampered\n' >> "$archive"
expect_failure verify_stable
mv -- "$work/pristine.tar.gz" "$archive"

(
  # The recipe is standalone, including when there are no upstream tags.
  source "$vcs/PKGBUILD"
  [[ $(pkgver) == "0.r1.g$commit" ]]
  git -C "$repo" -c tag.gpgsign=false tag 0.1.0
  [[ $(pkgver) == "0.1.0.r0.g$commit" ]]
  git -C "$repo" -c user.name=Tester -c user.email=test@example.invalid -c commit.gpgsign=false \
    commit --quiet --allow-empty -m after-tag
  next_commit=$(git -C "$repo" rev-parse --short=7 HEAD)
  [[ $(pkgver) == "0.1.0.r1.g$next_commit" ]]
)

cp -R -- "$stable" "$work/aur-stable"
cp -R -- "$vcs" "$work/aur-git"
mkdir -- "$work/aur-stable/.git" "$work/aur-git/.git"
compare_aur() {
  bash "$here/compare-aur.sh" "$work/repeat" "$work/aur-stable" "$work/aur-git"
}
compare_aur
bash "$here/compare-aur.sh" --package syschime "$work/repeat" "$work/aur-stable"
sed -i 's/pkgver = /pkgver = 1/' "$work/aur-git/.SRCINFO"
bash "$here/compare-aur.sh" --package syschime "$work/repeat" "$work/aur-stable"
expect_failure bash "$here/compare-aur.sh" --package syschime-git "$work/repeat" "$work/aur-git"
cp -- "$vcs/.SRCINFO" "$work/aur-git/.SRCINFO"
bash "$here/compare-aur.sh" --package syschime-git "$work/repeat" "$work/aur-git"
expect_failure bash "$here/compare-aur.sh" --package other "$work/repeat" "$work/aur-git"
touch -- "$work/aur-stable/.extra"
expect_failure compare_aur
rm -- "$work/aur-stable/.extra"
rm -- "$work/aur-git/.SRCINFO"
expect_failure compare_aur
cp -- "$vcs/.SRCINFO" "$work/aur-git/.SRCINFO"
printf 'modified\n' >> "$work/aur-git/LICENSE"
expect_failure compare_aur
cp -- "$vcs/LICENSE" "$work/aur-git/LICENSE"
rm -- "$work/aur-stable/PKGBUILD"
ln -s -- "$stable/PKGBUILD" "$work/aur-stable/PKGBUILD"
expect_failure compare_aur

local_checkout=$work/syschime
local_recipe=$local_checkout/packaging/arch
mkdir -p -- "$local_recipe" "$local_checkout/src" "$work/clean" "$work/overlap"
cp -- "$here/PKGBUILD" "$local_recipe/PKGBUILD"
cp -- "$repo/Cargo.toml" "$local_checkout/Cargo.toml"
touch -- "$local_checkout/src/keep"
clean_build() {
  makepkg -D "$1" --cleanbuild --nobuild --nodeps --noprepare --holdver \
    "BUILDDIR=$2" "PKGDEST=$work" "SRCDEST=$work/sources"
}
reject_build() {
  local output
  if output=$(clean_build "$1" "$2" 2>&1); then
    printf 'Unsafe build unexpectedly succeeded: %s (%s)\n' "$1" "$2" >&2
    exit 1
  fi
  grep -F 'Unsafe makepkg build path:' <<< "$output"
}
printf 'source /etc/makepkg.conf\nOPTIONS+=(strip debug)\n' > "$work/makepkg.conf"
package_paths=$(makepkg -D "$local_recipe" --config "$work/makepkg.conf" --packagelist \
  "BUILDDIR=$work/clean" "PKGDEST=$work" "SRCDEST=$work/sources")
grep -F "$work/syschime-0.1.0-1-" <<< "$package_paths"
grep -F "$work/syschime-debug-0.1.0-1-" <<< "$package_paths"
[[ ! -e $work/clean/syschime ]]
makepkg -D "$local_recipe" --printsrcinfo "BUILDDIR=$local_recipe" "PKGDEST=$work" \
  "SRCDEST=$work/sources" > "$work/local.SRCINFO"
grep -Fx 'pkgbase = syschime' "$work/local.SRCINFO"
clean_build "$local_recipe" "$work/clean"
touch -- "$work/clean/syschime/src/stale-build"
clean_build "$local_recipe" "$work/clean"
[[ ! -e $work/clean/syschime/src/stale-build ]]

git clone --quiet --mirror -- "$repo" "$work/sources/syschime"
reject_build "$local_recipe" "$work"
reject_build "$stable" "$work"
[[ -f $local_checkout/src/keep ]]
mkdir -p -- "$work/syschime-git/src" "$work/syschime-git/.git"
touch -- "$work/syschime-git/src/keep"
reject_build "$vcs" "$work"
[[ -f $work/syschime-git/src/keep ]]
rmdir -- "$work/syschime-git/.git"
clean_build "$vcs" "$work"
[[ ! -e $work/syschime-git/src/keep && -d $work/syschime-git/src/syschime/.git ]]
ln -s -- "$local_checkout" "$work/overlap/syschime"
reject_build "$stable" "$work/overlap"
mkdir -- "$work/overlap/syschime-git"
ln -s -- "$local_checkout/src" "$work/overlap/syschime-git/pkg"
reject_build "$vcs" "$work/overlap"
[[ -f $local_checkout/src/keep ]]
mkdir -p -- "$local_checkout/tests"
reject_build "$local_recipe" "$local_checkout/tests"

project=$(cd -- "$here/../.." && pwd -P)
notice_rel=usr/share/licenses/syschime/COPYRIGHT-library.html
notice=$work/sysroot/share/doc/rust/COPYRIGHT-library.html
mkdir -p -- "${notice%/*}"
printf 'Compiler bundled notice\n' > "$notice"
printf '#!/bin/sh\n[ "$RUSTUP_AUTO_INSTALL" = 0 ] || exit 1\nprintf "%%s\\n" "$TEST_RUST_SYSROOT"\n' > "$work/rustc"
chmod +x -- "$work/rustc"
install_files() {
  TEST_RUST_SYSROOT=$work/sysroot RUSTC=$work/rustc make -C "$project" install-files \
    "DESTDIR=$1" SYSCHIME_BIN=/usr/bin/true "RUST_STD_NOTICE=$2"
}
install_files "$work/staged" ''
cmp -- "$notice" "$work/staged/$notice_rel"
[[ $(stat -c %a -- "$work/staged/$notice_rel") == 644 ]]
override="$work/override notice.html"
printf 'Explicit bundled notice\n' > "$override"
install_files "$work/override-staged" "$override"
cmp -- "$override" "$work/override-staged/$notice_rel"
expect_failure install_files "$work/rejected" "$work/missing"
: > "$notice"
expect_failure install_files "$work/rejected" ''
[[ ! -e $work/rejected ]]

printf 'Packaging checks passed.\n'
