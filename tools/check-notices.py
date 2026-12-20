#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 Kirill Belousov

"""Generate third-party notices from the locally fetched Cargo lockfile (Python 3.11+)."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
from textwrap import dedent
import tomllib

ROOT = Path(__file__).resolve().parents[1]
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
MIT = {"license", "license-mit"}
APACHE = {"license-apache", "license-apache-2.0"}
LLVM = "license-apache-2.0_with_llvm-exception"
DUAL = {"MIT OR Apache-2.0", "Apache-2.0 OR MIT"}
TRIPLE = "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT"
LEGAL_NAME = re.compile(
    r"(?:licen[cs]es?|notices?|third[-_ ]?party[-_ ]?notices?|copyrights?|copying|unlicense|authors|patents)"
    r"(?:[-_.].*)?", re.IGNORECASE
)
COMMON_NOTICE = re.compile(r"(?:NOTICE|COPYRIGHT)(?:\.(?:txt|md))?", re.IGNORECASE)
MIT_START = re.compile(r"(?m)^[ \t]*Permission is hereby granted, free of charge,")
SOURCE_COPYRIGHT = re.compile(
    r"(?mi)^[ \t]*(?P<prefix>//[/!]?)(?![/!])[ \t]*"
    r"(?:Copyright[ \t]+[0-9(©]|SPDX-FileCopyrightText:)[^\n]*"
    r"(?:\n[ \t]*(?P=prefix)(?![/!])[^\n]*)*"
)
SOURCE_SPDX = re.compile(r"(?m)^[ \t]*//[/!]?[ \t]*SPDX-License-Identifier:[ \t]*(.*)$")
CC0_MARKER = re.compile(r"(?mi)^[ \t]*//[/!]?[ \t]*.*\b(?:Creative Commons|CC0)\b")
RUSTIX_VDSO = "src/backend/linux_raw/vdso.rs"

# Additional licensing documents reviewed for these published versions.
EXTRA_FILES = {
    "futures-lite 2.7.0": {"LICENSE-THIRD-PARTY"},
    "memchr 2.8.4": {"COPYING"},
    "parking 2.2.1": {"LICENSE-THIRD-PARTY"},
    "tracing-core 0.1.37": {"src/spin/LICENSE"},
    "uds_windows 1.2.1": {"THIRDPARTYNOTICES"},
}


class ReviewRequired(ValueError):
    pass


def normalize(text):
    # Keep wording, indentation and line wrapping. Ignore line endings and trailing space.
    return "\n".join(line.rstrip(" \t") for line in text.split("\n")).strip("\n")


def read_text(path):
    text = normalize(path.read_text(encoding="utf-8"))
    if not text.strip():
        raise ReviewRequired(f"empty licensing document: {path}")
    return text


def locked_packages():
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    command = [
        "cargo", "metadata", "--format-version", "1", "--all-features", "--locked", "--offline",
    ]
    result = subprocess.run(command, cwd=ROOT, capture_output=True, check=False)
    if result.returncode:
        raise ReviewRequired(
            "Cargo could not resolve the lockfile offline. Run `cargo fetch --locked` first.\n"
            + result.stderr.decode(errors="replace").strip()
        )
    metadata = json.loads(result.stdout)

    def identity(package):
        return package["name"], package["version"], package.get("source") or ""

    packages = {identity(package): package for package in metadata["packages"]}
    if set(packages) != {identity(package) for package in lock["package"]}:
        raise ReviewRequired("Cargo metadata does not match Cargo.lock; review dependency coverage")
    for (name, version, source), package in sorted(packages.items()):
        if not source and Path(package["manifest_path"]).resolve() == ROOT / "Cargo.toml":
            continue
        if source != CRATES_IO:
            raise ReviewRequired(f"{name} {version}: unhandled dependency source {source!r}")
        yield f"{name} {version}", package


def require_in(text, marker, package, path):
    if marker not in text:
        raise ReviewRequired(f"{package}: expected {marker!r} in {path}")


def reviewed_excerpt(package, files, crate):
    name = package.split()[0]
    if name == "udev":
        path, label = "README.md", "license excerpt"
        pattern = r"(?ms)^## License\n.*?(?=^#{1,6} |\Z)"
        markers = ("Copyright © 2017 Victoria Brekenfeld", "Copyright © 2015 David Cuddeback",
                   "Distributed under the [MIT License](LICENSE).")
    elif name == "uuid":
        path, label = "src/rng.rs", "vendored getrandom notice"
        pattern = r"(?ms)^[ \t]*Vendored from `getrandom`:.*?(?=^[ \t]*\*/[ \t]*$)"
        markers = ("Copyright (c) 2018-2024 The rust-random Project Developers",
                   "Copyright (c) 2014 The Rust Project Developers",
                   "Permission is hereby granted, free of charge,",
                   "The above copyright notice", 'THE SOFTWARE IS PROVIDED "AS IS"',
                   "DEALINGS IN THE SOFTWARE.")
    else:
        return []

    if path not in files:
        raise ReviewRequired(f"{package}: missing reviewed {label} in {path}")
    match = re.search(pattern, read_text(crate / path))
    if match is None:
        raise ReviewRequired(f"{package}: could not locate reviewed {label} in {path}")
    text = normalize(dedent(match[0]))
    for marker in markers:
        require_in(text, marker, package, path)
    return [(f"{path} ({label})", [text])]


def license_documents(package, metadata, files, crate):
    expression = metadata["license"]
    if metadata["license_file"] is not None:
        raise ReviewRequired(f"{package}: review Cargo license-file {metadata['license_file']!r}")
    selected = "MIT"
    alternate = set()
    extra = EXTRA_FILES.get(package, set()).copy()
    primary = MIT
    if expression in DUAL:
        alternate = APACHE
    elif expression == TRIPLE:
        alternate = APACHE | {LLVM}
        if package.startswith("wasi "):
            # The packaged README names the Apache license with the LLVM exception.
            require_in(read_text(crate / "README.md"),
                       "licensed under the Apache 2.0 license with the LLVM exception",
                       package, "README.md")
            primary, alternate = {LLVM}, APACHE | MIT
            selected = "Apache-2.0 WITH LLVM-exception"
    elif expression == "Unlicense OR MIT" and package == "memchr 2.8.4":
        alternate = {"unlicense"}
    elif expression == "(MIT OR Apache-2.0) AND Unicode-3.0" and package == "unicode-ident 1.0.27":
        selected = "MIT AND Unicode-3.0"
        alternate = APACHE
        extra.add("LICENSE-UNICODE")
    elif expression == "MIT OR Apache-2.0 OR LGPL-2.1-or-later" and package == "r-efi 7.2.0":
        primary = {"authors"}
    elif expression != "MIT":
        raise ReviewRequired(f"{package}: unhandled Cargo license expression {expression!r}")

    legal_files = {
        path for path in files if any(LEGAL_NAME.fullmatch(part) for part in Path(path).parts)
    }
    candidates = sorted(path for path in legal_files if path.lower() in primary)
    if len(candidates) != 1:
        raise ReviewRequired(f"{package}: expected one {selected} license file, found {candidates}")
    if missing := extra - legal_files:
        raise ReviewRequired(f"{package}: missing reviewed files: {', '.join(sorted(missing))}")
    main = candidates[0]
    for path in sorted(legal_files - {main} - extra):
        if COMMON_NOTICE.fullmatch(path):
            extra.add(path)
        elif path.lower() not in alternate:
            raise ReviewRequired(f"{package}: review additional licensing document {path}")

    text = read_text(crate / main)
    label = main
    if main.lower() == "authors":
        # Preserve the MIT terms and copyright from AUTHORS, not the other license options.
        for marker in ("AUTHORS-MIT:\n", "\nAUTHORS-ASL:", "\nCOPYRIGHT: ", "\nAUTHORS:"):
            require_in(text, marker, package, main)
        terms = text.split("AUTHORS-MIT:\n", 1)[1].split("\nAUTHORS-ASL:", 1)[0]
        copyright_text = text.split("\nCOPYRIGHT: ", 1)[1].split("\nAUTHORS:", 1)[0]
        text = normalize("COPYRIGHT: " + copyright_text + "\n" + terms)
        label += " (MIT and copyright excerpts)"
    if selected.startswith("MIT"):
        for marker in ("Permission is hereby granted, free of charge,",
                       "The above copyright notice", 'THE SOFTWARE IS PROVIDED "AS IS"'):
            require_in(text, marker, package, main)
        # Equal permission texts can share a section without dropping distinct attributions.
        start = MIT_START.search(text)
        if start is None:
            raise ReviewRequired(f"{package}: review MIT text in {main}")
        texts = [part for part in (normalize(text[:start.start()]), text[start.start():]) if part]
    else:
        require_in(text, "LLVM Exceptions to the Apache 2.0 License", package, main)
        texts = [text]

    documents = [(label, texts)]
    for path in sorted(extra):
        text = read_text(crate / path)
        if path == "LICENSE-UNICODE":
            require_in(text, "UNICODE LICENSE V3", package, path)
        elif path == "THIRDPARTYNOTICES":
            require_in(text, "Third Party Notices", package, path)
        documents.append((path, [text]))
    documents.extend(reviewed_excerpt(package, files, crate))
    return selected, documents


def source_notices(package, expression, files, crate):
    """Retain recognizable Rust copyright headers and the reviewed rustix excerpt."""
    groups = {}
    for path in files:
        if not path.endswith(".rs"):
            continue
        source = (crate / path).read_text(encoding="utf-8")
        for match in SOURCE_SPDX.finditer(source):
            license_id = match[1].strip()
            if license_id != expression and not (license_id in DUAL and expression in DUAL):
                raise ReviewRequired(f"{package}: review SPDX license {license_id!r} in {path}")
        for match in SOURCE_COPYRIGHT.finditer(source):
            text = normalize(re.sub(r"(?m)^[ \t]*//[/!]?[ \t]?", "", match[0]))
            groups.setdefault(text, set()).add(path)
        if package == "rustix 1.1.6" and path == RUSTIX_VDSO:
            # The referenced CC0 dedication requires no copy of its text; retain the upstream notice.
            start = "//! The following code is transliterated from\n"
            end = "//! # Safety\n"
            for marker in (start, end, "Creative Commons Zero License, version 1.0"):
                require_in(source, marker, package, path)
            excerpt = source[source.index(start):source.index(end)]
            text = normalize(re.sub(r"(?m)^//![ \t]?", "", excerpt))
            groups.setdefault(text, set()).add(path)
        elif CC0_MARKER.search(source):
            raise ReviewRequired(f"{package}: review Creative Commons terms in {path}")
    if package == "rustix 1.1.6" and RUSTIX_VDSO not in files:
        raise ReviewRequired(f"{package}: missing reviewed source notice in {RUSTIX_VDSO}")
    return [(f"{', '.join(sorted(paths))} (source notice)", [text])
            for text, paths in groups.items()]


def generate():
    text_ids = {}
    output = [
        "Third-party notices for syschime",
        "================================",
        "",
        "This inventory covers every third-party crate in Cargo.lock, including",
        "build and test dependencies and crates for non-Linux targets. Not all of",
        "these crates are incorporated into a Linux release binary. It does not",
        "inventory system libraries supplied separately by the operating system.",
        "",
        "The dependency entries show the license choice and refer to the texts below.",
        "Multiple text numbers on one line together reproduce that document or excerpt.",
        "To regenerate from a project checkout:",
        "  cargo fetch --locked && python3 tools/check-notices.py",
        "",
        "Dependencies",
        "------------",
    ]
    for package, metadata in locked_packages():
        crate = Path(metadata["manifest_path"]).parent
        files = sorted(path.relative_to(crate).as_posix() for path in crate.rglob("*") if path.is_file())
        selected, documents = license_documents(package, metadata, files, crate)
        documents.extend(source_notices(package, metadata["license"], files, crate))
        output.append(f"{package}: {selected}")
        for path, texts in documents:
            refs = [str(text_ids.setdefault(text, len(text_ids) + 1)) for text in texts]
            output.append(f"  {path}: text {', '.join(refs)}")
    output.extend(["", "Referenced texts", "----------------"])
    for text, number in text_ids.items():
        output.extend(["", f"Text {number}", "", text])
    return "\n".join(output) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="compare without writing")
    args = parser.parse_args()
    notices = ROOT / "THIRD-PARTY-NOTICES"
    try:
        generated = generate().encode("utf-8")
        if args.check:
            if not notices.is_file() or notices.read_bytes() != generated:
                raise ReviewRequired(
                    "THIRD-PARTY-NOTICES is missing or out of date; "
                    "run `python3 tools/check-notices.py` and review the diff"
                )
            print("THIRD-PARTY-NOTICES matches Cargo.lock and the cached crate texts.")
        else:
            notices.write_bytes(generated)
            print("Wrote THIRD-PARTY-NOTICES.")
    except (OSError, ValueError) as error:
        print(f"check-notices: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
