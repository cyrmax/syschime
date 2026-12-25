#!/usr/bin/env bash
# SPDX-License-Identifier: 0BSD
# SPDX-FileCopyrightText: 2026 Kirill Belousov
set -euo pipefail

usage() {
  printf 'Usage: bash packaging/arch/export-aur.sh VERSION SOURCE_ARCHIVE OUTPUT_DIR\n' >&2
}

fail() {
  printf 'AUR export: %s\n' "$1" >&2
  exit 1
}

if (( $# != 3 )); then
  usage
  exit 2
fi

version=$1
archive=$2
output=$3
recipe=$(dirname -- "${BASH_SOURCE[0]}")/PKGBUILD
base="syschime-$version"
[[ $version =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] ||
  fail 'VERSION must be a bare X.Y.Z version without leading zeroes.'

manifest=$(tar -xOzf "$archive" -- "$base/Cargo.toml") ||
  fail "Expected $base/Cargo.toml in $archive."
if ! awk -v version="$version" '
  /^\[package\]$/ { in_package = 1; next }
  /^\[/ { in_package = 0 }
  in_package && /^version[ \t]*=/ { split($0, parts, "\""); found = (parts[2] == version) }
  END { exit !found }
' <<< "$manifest"; then
  fail "The archive Cargo.toml does not declare version $version."
fi
checksum=$(sha256sum < "$archive")
checksum=${checksum%% *}

# git get-tar-commit-id reads only the first tar block. Drain the rest so gzip
# can verify the whole stream without a broken pipe.
read_archive_commit() {
  local status=0
  git get-tar-commit-id || status=$?
  cat > /dev/null
  return "$status"
}
commit=$(gzip -dc -- "$archive" | read_archive_commit) ||
  fail 'SOURCE_ARCHIVE must be a Git archive of a commit.'
[[ $commit =~ ^[0-9a-f]{40}$ ]] || fail 'The archive does not contain a valid Git commit ID.'

if ! awk '
  /^# BEGIN LOCAL$/ { if (state != 0) bad = 1; state = 1 }
  /^# END LOCAL$/   { if (state != 1) bad = 1; state = 2 }
  END { exit bad || state != 2 }
' "$recipe"; then
  fail "Expected one ordered pair of local recipe markers in $recipe."
fi

mkdir -p -- "$output"
for name in syschime syschime-git; do
  dir=$output/$name
  [[ ! -e $dir && ! -L $dir ]] || fail "Output already exists: $dir. Use a clean output directory."
done
stage=$(mktemp -d -- "$(realpath -e -- "$output")/.export-aur.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT

render_recipe() {
  sed '/^# BEGIN LOCAL$/,$d' "$recipe"
  cat
  sed '1,/^# END LOCAL$/d' "$recipe"
}

mkdir -- "$stage/syschime" "$stage/syschime-git"
{
  printf 'pkgname=syschime\npkgver=%s\n_source_dir=\n' "$version"
  cat <<'STABLE'
_source_subdir="syschime-$pkgver"
source=("$url/releases/download/$pkgver/$_source_subdir.tar.gz")
STABLE
  printf "sha256sums=('%s')\n" "$checksum"
} | render_recipe > "$stage/syschime/PKGBUILD"

{
  printf 'pkgname=syschime-git\npkgver=%s.r0.g%s\n' "$version" "${commit:0:7}"
  cat <<'VCS'
_source_dir=
_source_subdir=syschime
makedepends+=('git')
provides=('syschime')
conflicts=('syschime')
source=("$_source_subdir::git+$url.git")
sha256sums=('SKIP')

pkgver() {
  _enter_source || return
  local tags tag description count revision
  local -a matches=()
  tags=$(git for-each-ref --merged=HEAD --no-color --format='%(refname:lstrip=2)' refs/tags/) || return
  while IFS= read -r tag; do
    if [[ $tag =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
      matches+=(--match "$tag")
    fi
  done <<< "$tags"
  if (( ${#matches[@]} )); then
    description=$(git describe --tags --long --abbrev=7 "${matches[@]}") || return
    if [[ $description =~ ^([0-9]+\.[0-9]+\.[0-9]+)-([0-9]+)-g([0-9a-f]+)$ ]]; then
      printf '%s.r%s.g%s\n' "${BASH_REMATCH[@]:1}"
    else
      printf 'Unexpected git describe output: %s\n' "$description" >&2
      return 1
    fi
  else
    count=$(git rev-list --count HEAD) || return
    revision=$(git rev-parse --short=7 HEAD) || return
    printf '0.r%s.g%s\n' "$count" "$revision"
  fi
}
VCS
} | render_recipe > "$stage/syschime-git/PKGBUILD"

for name in syschime syschime-git; do
  dir=$stage/$name
  install -m644 -- "$(dirname -- "$recipe")/LICENSE" "$dir/LICENSE"
  LC_ALL=C makepkg -D "$dir" --printsrcinfo "BUILDDIR=$dir" "SRCDEST=$stage" \
    "PKGDEST=$stage" "LOGDEST=$stage" "SRCPKGDEST=$stage" > "$dir/.SRCINFO"
done
for name in syschime syschime-git; do
  mv -T --update=none-fail -- "$stage/$name" "$output/$name"
  printf 'Exported %s\n' "$output/$name"
done
