<!-- SPDX-FileCopyrightText: 2026 Kirill Belousov -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Changelog

## Unreleased

- Keep desktop notifications and scripts moving independently during short delays.
  Omit service-provided error details from delivery and network diagnostics.
- Preserve network, Bluetooth and battery changes that arrive during property reads.
  Ignore outdated battery readings when UPower restarts.
- Report critical batteries even when another device is unavailable and retry uncertain power changes when that device reports again.
  A rise from above 98% to 100% can rearm an early critical warning once UPower clears it.
- Report Bluetooth disconnections consistently when an adapter disappears.
  Skip unrelated Bluetooth and power signals before they reach Syschime.
- Preserve rapid radio changes and protect active device state from PCI traffic.
  Don't mistake a disc eject request for a confirmed removal.
- Install the current binary when Cargo uses a custom build target.
  Ignore prerelease tags when deriving the Arch development package version.

## 0.1.0

This is the first version of Syschime for testing on Linux desktops and laptops.

- Monitor hardware and storage with udev, networking with NetworkManager, Bluetooth with BlueZ and battery levels with UPower.
- Use the configured low battery threshold when a usable percentage is available, while still reporting critical UPower warnings.
- Report external power connections and disconnections with the system battery percentage when available.
- Send desktop notifications, run a user-selected executable, or use both outputs.
  Exclude specific events independently with `delivery.desktop_exclude` and `delivery.script_exclude`; both lists are empty by default.
- Check your TOML configuration with `syschime --check-config` before starting any monitors.
  Syschime rejects invalid settings and unknown keys and warns when it uses a default for a missing key.
- Start Syschime with your graphical session using the included systemd user service.

The source distribution includes an example configuration and an Arch Linux package recipe.

## Compatibility policy

The following are public interfaces:

- Configuration paths, keys, types and defaults.
- Command-line flags, exit codes and their meanings.
- Arguments passed to scripts, including event identifiers and urgency values.

New event identifiers may appear in any release.
If your script encounters an unfamiliar event, treat it as an ordinary notification or ignore it.
Titles and bodies are display text, not a data format.

Deprecated settings continue to work with a warning that names the replacement and the release in which the old setting will be removed.
For a breaking change, we'll include a migration example here and bump the major version (the minor version before 1.0).
We keep a copy of each released configuration in `tests/compat/` to test it against newer versions.
