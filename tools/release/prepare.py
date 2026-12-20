#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Kirill Belousov
# SPDX-License-Identifier: Apache-2.0

"""Validate the checkout and prepare release assets from its committed tree."""

import argparse
from pathlib import Path
import re
import subprocess
import tomllib

VERSION = re.compile(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")
COMMIT = re.compile(r"[0-9a-f]{40}")


def git(*args: str) -> str:
    return subprocess.check_output(("git", *args), text=True).strip()


def release_notes(version: str) -> str:
    changelog = git("show", "HEAD:CHANGELOG.md")
    sections = re.split(r"^## ", changelog, flags=re.MULTILINE)
    highlights = ""
    for section in sections[1:]:
        heading, _, body = section.partition("\n")
        if heading == version:
            highlights = body.strip()
            break
    assets = (
        "### Downloads\n\n"
        f"- `syschime-{version}.tar.gz`: source archive used by the stable Arch recipe.\n"
        "- `*.pkg.tar.zst`: Arch Linux x86_64 package; install with `sudo pacman -U <package>`.\n"
        "- `SHA256SUMS`: download alongside the assets and verify with `sha256sum -c SHA256SUMS`.\n"
    )
    return f"{highlights}\n\n{assets}" if highlights else assets


def prepare(output: Path, event_sha: str, tag: str | None) -> str:
    if not COMMIT.fullmatch(event_sha):
        raise ValueError("Expected a full Git event SHA")
    if git("rev-parse", "HEAD") != git("rev-parse", "--verify", f"{event_sha}^{{commit}}"):
        raise ValueError("The checkout does not match the Git event commit")

    version = tomllib.loads(git("show", "HEAD:Cargo.toml"))["package"]["version"]
    if not isinstance(version, str) or not VERSION.fullmatch(version):
        raise ValueError("Cargo.toml package.version must be a canonical X.Y.Z version")
    if tag is not None:
        if not VERSION.fullmatch(tag) or tag != version:
            raise ValueError("The tag must be bare canonical X.Y.Z and match Cargo.toml")
        status = subprocess.run(
            ("git", "merge-base", "--is-ancestor", "HEAD", "refs/remotes/origin/main"),
            check=False,
        ).returncode
        if status != 0:
            raise ValueError("Cannot verify that the tag commit is reachable from origin/main")

    output.mkdir()
    prefix = f"syschime-{version}"
    with (output / f"{prefix}.tar.gz").open("xb") as stream:
        with subprocess.Popen(
            ("git", "-c", "tar.umask=0022", "archive", "--format=tar", f"--prefix={prefix}/", "HEAD"),
            stdout=subprocess.PIPE,
        ) as archive:
            with archive.stdout as source:
                subprocess.run(("gzip", "-n"), stdin=source, stdout=stream, check=True)
            if archive.wait() != 0:
                raise ValueError("git archive failed")
    (output / "release-notes.md").write_text(release_notes(version), encoding="utf-8")
    return version


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new asset directory with an existing parent")
    parser.add_argument("event_sha", help="Git event SHA (commit or tag object)")
    parser.add_argument("--tag", help="validate a release tag, otherwise rehearse without publishing")
    args = parser.parse_args()
    try:
        print(prepare(args.output, args.event_sha, args.tag))
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"release preparation: {error}\n")


if __name__ == "__main__":
    main()
