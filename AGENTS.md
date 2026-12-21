<!-- SPDX-FileCopyrightText: 2026 Kirill Belousov -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Working on syschime

Syschime runs in a Linux user session and reports changes to hardware, networks and batteries.
It leaves device management, network configuration and mounting to other programs, and displays messages through the user's notification daemon.
Read `README.md` for supported environments, public interfaces and manual checks.

## Observing the system

Use stable Rust and keep `unsafe_code = "forbid"` in force for every target.
Do not introduce FFI or bypass the lint.
If safe APIs cannot meet a requirement, stop for a design decision and bring evidence, including measured costs.

Stay unprivileged: no root helpers, capabilities, input-event readers, D-Bus eavesdropping or new system policy.
Treat device names, network data and bus messages as untrusted.
Never build shell commands from them or put identifiers and network details in routine logs.

Subscribe before reading the initial state so changes during startup can be observed.
Do not add polling, recurring wakeups, active connectivity probes or background scans.
Filter irrelevant events early and bound queues, timeouts and retained state.
When changing a hot path, compare idle wakeups and work per event before and after the change.

Give each fact a single authority.
A new source owns its subscriptions, state and transition tests, and sends `Event` values through `Tx`.
Register it in `src/main.rs` and `src/config.rs`.
Reuse `src/bus.rs` for system services and keep external protocol formatting and process management in `src/delivery.rs`.

Never infer a state transition from a failed read.
Distinguish unknown state, an unavailable service and a confirmed disconnection.
Suppress duplicates, discard removed objects and rebuild state when a service changes owners.
If an optional service is missing, keep the other sources running.
Report failures with enough context to act on them, without repeating the same warning.

## Configuration and compatibility

Validate the entire TOML file before starting any source or output.
Reject unknown keys at every depth, wrong types, invalid ranges and inconsistent combinations.
Warn for **each** missing field that takes a default.
Update `config.toml` and the tests together so the complete example always parses without warnings.

Preserve configuration paths, keys, types and defaults, CLI flags, exit codes and their meanings, event identifiers, hook arguments and urgency values.
New identifiers are additive; display text is not a machine interface.
Keep released fixtures in `tests/compat/` immutable.
Add a fixture for each new schema and run old fixtures against the current binary.

Deprecate before removing anything.
Keep the old spelling or behavior working and name the replacement and exact removal release in both the warning and `CHANGELOG.md`.
Reject conflicting old and new settings and never silently reinterpret existing input.

A breaking change needs explicit approval, a major version bump (minor before 1.0), a migration example and an explicit compatibility test for the new boundary.

## Builds and distribution

Keep `cargo build` and `cargo test` independent of packaging and release tools.
Normal builds must work without a Git checkout, network service, Python or notification server.
Keep `make check` easy to run locally.

Use established, maintained dependencies with a test suite.
Justify new runtime dependencies and check their enabled features and native requirements.
Keep `Cargo.lock` tracked and review both the diff and dependency notices whenever it changes.
Keep package metadata, version, README and changelog consistent.

Preserve existing attributions and add accurate SPDX copyright and license identifiers to new first-party files.
Use Apache-2.0 for the application and 0BSD for Arch recipes and their packaging helpers.
Do not add headers to generated lockfiles, license texts or compatibility fixtures.

Read `RELEASING.md` before changing distribution or release automation.
Never put a `PKGBUILD` in the repository root: `makepkg -C` can delete the Rust source directory.
Use one recipe source for all Arch variants and never hand-edit exported AUR files.

Never create or push release tags, publish packages or handle signing keys without the owner's explicit authorization for that operation.

## Writing for readers

Use concise English in code, documentation and commit messages.
Start the README with what people can do with Syschime.
Keep setup, usage and troubleshooting guidance there.
Keep release procedures in `RELEASING.md`, user-visible changes in `CHANGELOG.md` and design decisions in tests or commit messages.
An implementation requirement belongs in user documentation only if it affects the reader's choices or expectations.
Do not maintain a development diary.

Write in plain, natural English and keep related ideas together.
Use a longer sentence when it makes a connection clearer, and a concrete example when it saves the reader from guessing.
In Markdown prose, start each sentence on a new source line and use blank lines between paragraphs.

Put prerequisites before the action they apply to.
Show shell commands one at a time and explain what each does.
Keep safeguards against data loss.
In a checklist, give each item one outcome the reader can verify.

## Verification and delivery

Run `make check` before proposing a change.
For behavior changes, add focused transition and failure tests covering duplicates, out-of-order signals, startup, removal and reconnection where relevant.
Use a private bus for D-Bus integration tests, never the developer's desktop.
Automated tests must not change the host's network, devices, radios or power settings.

For installation or release changes, run `cargo build --release --locked` and verify a staged `make install DESTDIR=...`.
For those changes, also run `make arch` on Arch as an ordinary user and inspect the package contents.
Do not install or enable services on the build host.
Report which hardware paths you could not exercise on a laptop.

Keep commits atomic.
Before integrating into `main`, obtain an independent review of the final diff.
Changes to privilege boundaries, process execution, concurrent delivery or subscription races require specialist review.
Resolve blocking findings and recheck affected paths.
Do not merge on a failed or missing required check.
