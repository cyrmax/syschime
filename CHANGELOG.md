<!-- SPDX-FileCopyrightText: 2026 Kirill Belousov -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Changelog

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
