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
  git -C "$repo" -c user.name=Tester -c user.email=test@example.invalid -c tag.gpgsign=false \
    tag -a 0.2.0-rc.1 -m candidate
  actual=$(pkgver)
  if [[ $actual != "0.1.0.r1.g$next_commit" ]]; then
    printf 'A closer RC changed pkgver: expected %s, got %s\n' "0.1.0.r1.g$next_commit" "$actual" >&2
    exit 1
  fi
  expected="0.1.0.r1.g$next_commit"
  failed=0
  for setting in column.tag column.ui color.ui; do
    git -C "$repo" config --local "$setting" always
    actual=$(pkgver)
    if [[ $actual != "$expected" ]]; then
      printf 'Git setting %s=always changed pkgver: expected %s, got %s\n' "$setting" "$expected" "$actual" >&2
      failed=1
    fi
    git -C "$repo" config --local --unset "$setting"
  done
  [[ $failed == 0 ]]
  git -C "$repo" -c user.name=Tester -c user.email=test@example.invalid -c commit.gpgsign=false \
    commit --quiet --allow-empty -m after-rc
  git -C "$repo" -c tag.gpgsign=false tag 0.02.0
  [[ $(pkgver) == "0.1.0.r2.g$(git -C "$repo" rev-parse --short=7 HEAD)" ]]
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
licenses=usr/share/licenses/syschime
sysroot="$work/fixture sysroot"
std=$sysroot/share/doc/rust/COPYRIGHT-library.html
unicode=$sysroot/share/doc/rust/licenses/Unicode-3.0.txt
mkdir -p -- "${unicode%/*}"
printf 'Compiler bundled notice\n' > "$std"
printf 'Compiler bundled Unicode notice\n' > "$unicode"
install_files() {
  make -C "$project" -f "${5:-Makefile}" install-files "DESTDIR=$1" SYSCHIME_BIN=/usr/bin/true \
    "SYSCHIME_RUST_SYSROOT=$2" "RUST_STD_NOTICE=$3" "RUST_UNICODE_NOTICE=$4"
}
check_notices() {
  cmp -- "$2" "$1/$licenses/COPYRIGHT-library.html"
  cmp -- "$3" "$1/$licenses/Unicode-3.0.txt"
  [[ $(stat -c %a -- "$1/$licenses/COPYRIGHT-library.html" "$1/$licenses/Unicode-3.0.txt") == $'644\n644' ]]
}
install_files "$work/staged" "$sysroot" '' ''
check_notices "$work/staged" "$std" "$unicode"
std_override="$work/override notice.html"
unicode_override="$work/override Unicode.txt"
printf 'Explicit bundled notice\n' > "$std_override"
printf 'Explicit bundled Unicode notice\n' > "$unicode_override"
install_files "$work/override-staged" '' "$std_override" "$unicode_override"
check_notices "$work/override-staged" "$std_override" "$unicode_override"
expect_failure install_files "$work/rejected" '' "$std_override" ''
expect_failure install_files "$work/rejected" "$sysroot" '' "$work/missing"

# Relocate only the /usr guard in a copy so the test needs no mount privileges.
sed 's@ = /usr ]@ = "$${TEST_ARCH_SYSROOT}" ]@g' "$project/Makefile" > "$work/arch.mk"
arch_root=$work/arch-sysroot
arch_std=$arch_root/share/licenses/rust/COPYRIGHT-library.html.rustc
arch_unicode=$arch_root/share/doc/rustc/licenses/Unicode-3.0.txt
mkdir -p -- "${arch_std%/*}" "${arch_unicode%/*}"
cat > "$work/arch-notice.html" <<'EOF'
<div style="border:1px solid black; padding: 5px;">
    <p>
    <b>File/Directory:</b> <code>library/core/src/unicode</code>
    </p>
    <p><b>License:</b> Unicode-3.0</p>
    <p><b>Copyright:</b> 1991-2024 Unicode, Inc</p>
</div>
EOF
cp -- "$work/arch-notice.html" "$arch_std"
install_arch_files() {
  TEST_ARCH_SYSROOT=$arch_root install_files "$1" "$arch_root" "${2:-}" "${3:-}" "$work/arch.mk"
}
install_arch_files "$work/arch-fallback"
check_notices "$work/arch-fallback" "$arch_std" "$project/packaging/Unicode-3.0.txt"
expect_failure install_files "$work/rejected" "$arch_root" "$arch_std" ''
expect_failure install_arch_files "$work/rejected" '' "$work/missing"
install_arch_files "$work/arch-override" '' "$unicode_override"
check_notices "$work/arch-override" "$arch_std" "$unicode_override"
: > "$arch_unicode"
expect_failure install_arch_files "$work/rejected"
cp -- "$unicode" "$arch_unicode"
install_arch_files "$work/arch-docs"
check_notices "$work/arch-docs" "$arch_std" "$arch_unicode"
rm -- "$arch_unicode"
sed 's/1991-2024/1991-2025/' "$work/arch-notice.html" > "$arch_std"
sed 's|library/core/src/unicode|library/unrelated|' "$work/arch-notice.html" >> "$arch_std"
expect_failure install_arch_files "$work/rejected"
sed 's/Unicode-3.0/Unicode-DFS-2016/' "$work/arch-notice.html" > "$arch_std"
expect_failure install_arch_files "$work/rejected"
: > "$arch_std"
expect_failure install_arch_files "$work/rejected" "$std_override"

cat > "$work/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$1" >> "$TEST_CARGO_LOG"
case $1 in
  install)
    [[ $# == 12 && $2 == --quiet && $3 == --locked && $4 == --no-track &&
      $5 == --path && $6 == . && $7 == --bin && $8 == syschime && $9 == --root && ${11} == --target-dir ]]
    if [[ ${TEST_CARGO_SKIP_ARTIFACT:-} != 1 ]]; then
      install -Dm755 /usr/bin/true "${10}/bin/syschime"
    fi
    ;;
  rustc)
    [[ $# == 10 && $2 == --release && $3 == --frozen && $4 == --bin && $5 == syschime ]]
    [[ $6 == --target-dir && $8 == -- && $9 == --print && ${10} == sysroot ]]
    [[ $RUSTUP_AUTO_INSTALL == 0 ]]
    printf '%s\n' "$TEST_RUST_SYSROOT"
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x -- "$work/cargo"
public_install() {
  local target=$1 dest=$2
  shift 2
  TEST_CARGO_LOG=$work/cargo.log TEST_RUST_SYSROOT=$sysroot make -C "$project" "$@" \
    install "CARGO=$work/cargo" "CARGO_TARGET_DIR=$target" "DESTDIR=$dest" \
    SYSCHIME_BIN=/usr/bin/false SYSCHIME_RUST_SYSROOT=/wrong RUST_STD_NOTICE= RUST_UNICODE_NOTICE=
}
public_install "$work/dry-target" "$work/dry-stage" -n
[[ ! -e $work/cargo.log && ! -e $work/dry-target && ! -e $work/dry-stage ]]
public_install "$work/custom target" "$work/public-staged"
cmp -- /usr/bin/true "$work/public-staged/usr/bin/syschime"
check_notices "$work/public-staged" "$std" "$unicode"
TEST_CARGO_SKIP_ARTIFACT=1 expect_failure public_install "$work/custom target" "$work/no-artifact"
[[ ! -e $work/no-artifact ]]
expect_failure make -C "$project" install-files "DESTDIR=$work/no-binary" \
  "SYSCHIME_BIN=$work/absent" "RUST_STD_NOTICE=$std" "RUST_UNICODE_NOTICE=$unicode"
[[ ! -e $work/no-binary ]]

# Exercise Cargo's actual output layout with a stale artifact in the other layout.
fixture=$work/install-fixture
target="$fixture/custom target"
mkdir -p -- "$fixture/src" "$fixture/.cargo" "$target/release"
cp -- "$project"/{Makefile,README.md,config.toml,LICENSE,NOTICE,THIRD-PARTY-NOTICES} "$fixture/"
mkdir -- "$fixture/packaging"
cp -- "$project/packaging/syschime.service" "$fixture/packaging/"
printf '[package]\nname = "syschime"\nversion = "0.1.0"\nedition = "2024"\n' > "$fixture/Cargo.toml"
printf 'fn main() { println!("fresh binary"); }\n' > "$fixture/src/main.rs"
(cd -- "$fixture" && cargo generate-lockfile --offline)
host=$(rustc -vV | sed -n 's/^host: //p')
[[ -n $host ]]
stale=$target/release/syschime
printf 'stale syschime' > "$stale"
chmod +x -- "$stale"
fixture_install() {
  make -C "$fixture" install "CARGO_TARGET_DIR=$target" "DESTDIR=$1" \
    "RUST_STD_NOTICE=$std" "RUST_UNICODE_NOTICE=$unicode"
}
check_fixture_install() {
  local staged=$1/usr/bin/syschime fresh=$target/$host/release/syschime
  if ! cmp -- "$fresh" "$staged"; then
    printf 'Expected the current Cargo artifact (%s bytes), staged %s bytes: %s\n' \
      "$(stat -c %s -- "$fresh")" "$(stat -c %s -- "$staged")" "$staged" >&2
    exit 1
  fi
  [[ $(cat -- "$stale") == 'stale syschime' ]]
}
CARGO_BUILD_TARGET=host-tuple fixture_install "$work/env-staged"
check_fixture_install "$work/env-staged"
printf '[build]\ntarget = "%s"\n' "$host" > "$fixture/.cargo/config.toml"
(unset CARGO_BUILD_TARGET; fixture_install "$work/config-staged")
check_fixture_install "$work/config-staged"
printf '[build]\ntarget = ["%s", "wasm32-unknown-unknown"]\n' "$host" > "$fixture/.cargo/config.toml"
(unset CARGO_BUILD_TARGET; expect_failure fixture_install "$work/multi-target-staged")
[[ ! -e $work/multi-target-staged ]]

: > "$unicode"
expect_failure install_files "$work/rejected" "$sysroot" '' ''
[[ ! -e $work/rejected ]]

printf 'Packaging checks passed.\n'
