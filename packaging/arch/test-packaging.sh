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

archive=$work/syschime-0.1.0.tar.gz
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
  makepkg -D "$stable" --verifysource --nodeps "BUILDDIR=$work" "PKGDEST=$work" "SRCDEST=$work"
}
verify_stable
printf 'tampered\n' >> "$archive"
expect_failure verify_stable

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
mkdir -p -- "$local_checkout/packaging/arch" "$local_checkout/src" "$work/syschime-local/src" "$work/overlap"
cp -- "$here/PKGBUILD" "$local_checkout/packaging/arch/PKGBUILD"
cp -- "$repo/Cargo.toml" "$local_checkout/Cargo.toml"
touch -- "$work/syschime-local/src/stale-build" "$local_checkout/src/keep"
clean_local() {
  makepkg -D "$local_checkout/packaging/arch" --cleanbuild --nobuild --nodeps --noprepare \
    "BUILDDIR=$1" "PKGDEST=$work" "SRCDEST=$work"
}
clean_local "$work"
[[ ! -e $work/syschime-local/src/stale-build && -f $local_checkout/src/keep ]]
ln -s -- "$local_checkout" "$work/overlap/syschime-local"
expect_failure clean_local "$work/overlap"
[[ -f $local_checkout/src/keep ]]

printf 'Packaging checks passed.\n'
