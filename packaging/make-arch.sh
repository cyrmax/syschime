#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "$0")/.."
if (( EUID == 0 )); then
  printf '%s\n' 'Run make arch as an ordinary user, not as root.' >&2
  exit 1
fi

for file in Cargo.toml Cargo.lock Makefile README.md config.toml packaging/syschime.service; do
  if [[ ! -f $file ]]; then
    printf 'Missing package input: %s\n' "$file" >&2
    exit 1
  fi
done

umask 022
mkdir -p target/arch
work=$(mktemp -d -- "$(pwd -P)/target/arch/build.XXXXXXXX")
cp packaging/PKGBUILD "$work/PKGBUILD"
# Include current tracked files and unignored new files, even before a commit.
git ls-files --cached --others --exclude-standard --deduplicate -z -- \
  Cargo.toml Cargo.lock Makefile README.md CHANGELOG.md config.toml src tests \
  packaging/syschime.service |
  while IFS= read -r -d '' path; do
    if [[ -e $path || -L $path ]]; then
      printf '%s\0' "$path"
    fi
  done |
  tar --create --gzip --file="$work/syschime-src.tar.gz" --null --no-recursion \
    --transform='flags=rh;s,^,syschime/,' --files-from=-

run_makepkg() {
  env -u MAKEFLAGS -u MFLAGS -u MAKEOVERRIDES \
    BUILDDIR="$work" PKGDEST="$work" SRCDEST="$work" LOGDEST="$work" \
    makepkg "$@"
}

printf 'Arch build directory: %s\n' "$work"
cd -- "$work"
run_makepkg
package=$(run_makepkg --packagelist)
if [[ ! -f $package ]]; then
  printf 'Expected Arch package not found: %s\n' "$package" >&2
  exit 1
fi
printf 'Arch package: %s\n' "$package"
