<!-- SPDX-FileCopyrightText: 2026 Kirill Belousov -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Changelog

## 0.1.0

First version for testing on Linux desktops and laptops. No previously released configuration or deprecated fields.

- Monitor hardware and storage with udev, networking with NetworkManager, Bluetooth with BlueZ and battery levels with UPower.
- Send desktop notifications, run a user-selected executable, or use both outputs.
- Check the TOML configuration before starting. Reject invalid settings and unknown keys. Report defaults for missing keys.
- Include a systemd user unit, an example configuration and Arch Linux packaging for local builds and releases.

## Compatibility policy

Configuration keys and defaults, CLI flags and exit meanings, event identifiers, hook arguments and urgency values are public interfaces. New event identifiers may appear in any release. Treat an unfamiliar event as an ordinary notification or ignore it. Titles and bodies are display text, not a data format.

Deprecated settings continue to work with a warning that names the replacement and removal release. A breaking change requires a migration note here and a new major version (a new minor version before 1.0). Released configuration fixtures remain in `tests/compat/`.
