# Working on syschime

Syschime observes Linux laptop state in the user session. It reports changes; it does not manage devices, configure the network, mount storage or render notifications. Read `README.md` for the supported environments, public interfaces and manual checks. Keep code, documentation and commit messages in concise English.

## Design constraints

- Use stable Rust. Keep `unsafe_code = "forbid"` in force for all targets. Do not introduce FFI or bypass the lint. If safe APIs cannot meet a requirement, stop for a design decision with evidence and measured costs.
- Stay unprivileged. Do not add root helpers, capabilities, input-event readers, D-Bus eavesdropping or new system policy. Treat device names, network data and bus messages as untrusted. Never build shell commands from them. Keep identifiers and network details out of routine logs.
- Subscribe before taking a baseline. Observe changes, not periodic snapshots. Do not add polling, recurring wakeups, active connectivity probes or background scans. Filter irrelevant events early. Bound queues, timeouts and retained state. For a hot-path change, compare idle wakeups and work per event before and after.
- Keep one authority for each fact. A new source owns its subscriptions, state and transition tests. It sends `Event` values through `Tx`; register it in `src/main.rs` and `src/config.rs`. Reuse `src/bus.rs` for system services. Keep formatting for external protocols and process management in `src/delivery.rs`.
- Distinguish unknown, unavailable and disconnected. Do not invent a transition from a failed read. Suppress duplicate reports, discard removed objects and rebuild state on service replacement. Missing optional services must not silence unrelated sources. Surface failures with actionable context, not a stream of repeated warnings.

## Contracts and releases

- Validate the entire TOML file before starting any source or output. Reject unknown keys at every depth, wrong types, invalid ranges and inconsistent combinations. Warn for **each** missing defaulted field. Update `config.toml` and tests together; a complete current example must parse without warnings.
- Preserve config paths, keys, types and defaults, CLI flags and exit meanings, event identifiers, hook arguments and urgency values. Text for humans is not a machine interface. New event identifiers are additive. Keep released fixtures in `tests/compat/` immutable. Add a fixture for each new schema and run old fixtures against the current binary.
- Deprecate before removing. Keep the old spelling or behavior working, warn with the replacement and exact removal release, and document both in `CHANGELOG.md`. Reject conflicting old and new settings. A breaking change needs explicit approval, a major version bump (minor before 1.0), a migration example and an explicit compatibility test for the new boundary. Never silently reinterpret existing input.
- Use established, maintained dependencies with a test suite. Justify new runtime dependencies, check their enabled features and native requirements, and review `Cargo.lock` changes. Keep the lockfile tracked. Keep package metadata, version, README and changelog consistent.

## Verification and delivery

- Run `make check` before proposing a change. For behavior changes, add focused transition and failure tests. Include duplicates, out-of-order signals, startup, removal and reconnection where relevant. For D-Bus integration use a private bus, not the developer's desktop. Never modify real network, radio or power state in automated tests.
- For installation or release changes, build with `cargo build --release --locked`, verify a staged `make install DESTDIR=...`, and run `make arch` on Arch as an ordinary user. Inspect the package contents. Do not install or enable services on the build host. Report hardware paths not exercised on a laptop.
- Keep commits atomic. Obtain independent review of the final diff before integration into `main`, with specialist review for privilege boundaries, process execution, concurrent delivery or subscription races. Resolve blocking findings and recheck affected paths. Do not merge on a failed or missing required check.
- Keep operational guidance in the README, changes for users in the changelog and decisions in tests or commit messages. Do not maintain a development diary.
