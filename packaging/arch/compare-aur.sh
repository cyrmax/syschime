#!/usr/bin/env bash
# SPDX-License-Identifier: 0BSD
# SPDX-FileCopyrightText: 2026 Kirill Belousov
set -euo pipefail
shopt -s dotglob nullglob

usage() {
  printf 'Usage: bash packaging/arch/compare-aur.sh EXPORT_DIR STABLE_CHECKOUT GIT_CHECKOUT\n' >&2
  printf '   or: bash packaging/arch/compare-aur.sh --package {syschime|syschime-git} EXPORT_DIR CHECKOUT\n' >&2
  exit 2
}

fail() {
  printf 'AUR comparison: %s\n' "$1" >&2
  exit 1
}

check_layout() {
  local dir=$1 allow_git=$2 entry
  [[ -d $dir && ! -L $dir && -r $dir && -x $dir ]] || fail "Cannot read directory: $dir."
  for entry in "$dir"/*; do
    case ${entry##*/} in
      .SRCINFO|LICENSE|PKGBUILD) ;;
      .git) [[ $allow_git == yes ]] || fail "Unexpected entry: $entry." ;;
      *) fail "Unexpected entry: $entry." ;;
    esac
  done
  for entry in .SRCINFO LICENSE PKGBUILD; do
    [[ -f $dir/$entry && ! -L $dir/$entry ]] || fail "Expected a regular file: $dir/$entry."
  done
}

compare() {
  local export_dir=$1 checkout=$2 file
  check_layout "$export_dir" no
  check_layout "$checkout" yes
  for file in .SRCINFO LICENSE PKGBUILD; do
    diff -u -- "$export_dir/$file" "$checkout/$file"
  done
  printf 'Matches: %s\n' "$checkout"
}

if [[ ${1:-} == --package ]]; then
  (( $# == 4 )) || usage
  case $2 in
    syschime|syschime-git) compare "$3/$2" "$4" ;;
    *) usage ;;
  esac
else
  (( $# == 3 )) || usage
  compare "$1/syschime" "$2"
  compare "$1/syschime-git" "$3"
fi
