<!-- SPDX-FileCopyrightText: 2026 Kirill Belousov -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# syschime

Syschime monitors Linux hardware, network and battery changes. It sends events to your existing notification daemon, runs a script, or does both. **It is not a notification server.**

It runs as your user on desktops and laptops. It listens to udev and D-Bus without polling. It does not mount drives, control radios, scan Wi-Fi or probe the Internet. Wayland and X11 use the same session D-Bus API. A full desktop environment and a system tray are not required. Run one instance per session.

## Install

```sh
git clone https://github.com/cyrmax/syschime.git
cd syschime
```

### Arch Linux (from a project checkout)

Install `base-devel` and `git`. To build, resolve missing dependencies and install from the current checkout, run this as an ordinary user:

```sh
(cd packaging/arch && makepkg -Csi)
```

Keep `makepkg` in that directory. **Do not move `PKGBUILD` to the project root:** `-C` removes the build's `src/` directory. Only dependency and package installation need elevated privileges.

To build without installing, have stable Rust with Cargo, `systemd-libs` and `dbus` available, then run:

```sh
make arch
```

Both commands use the same local recipe, including uncommitted source changes. The output follows `makepkg.conf` (`packaging/arch/` by default). Run `sudo pacman -U /path/to/syschime-0.1.0-1-x86_64.pkg.tar.zst` with the printed **main** package path. A separate debug package is optional.

If the same version is already built, `makepkg -i` can reuse the old package. To rebuild after local edits, use `make arch MAKEPKG_FLAGS=-f` or `(cd packaging/arch && makepkg -Cfsi)`.

The package installs the binary, a systemd user unit, documentation, license notices and an example at `/usr/share/doc/syschime/config.toml`. It does not enable the unit or change your configuration.

For all sources and desktop delivery, have `networkmanager`, `bluez`, `upower` and a notification server installed. Use the existing services on your system. Do not start a second network manager. Without a given service, its monitor waits for the service to appear. Syschime requests UPower activation once if needed.

### Build with Cargo on Linux

Install current stable Rust, a C toolchain, pkg-config and libudev development files (`libudev-dev` on Debian). For development, run `cargo build`. For an optimized build, run `cargo build --release --locked` and use `target/release/syschime`. Neither command requires Make, Python or a running desktop session.

To install only the binary in `~/.cargo/bin`:

```sh
cargo install --locked --path .
```

From a project checkout, run `make install DESTDIR="$PWD/target/stage"` to stage the complete installation without writing to `/usr`. With the default paths, the application files match those in the Arch package. Only pacman tracks them for upgrades and removal. Package flags and debug symbol handling can change the binary. Standard library notices come from the Rust toolchain used for each build. If your distribution stores them elsewhere, set `RUST_STD_NOTICE` and `RUST_UNICODE_NOTICE` to the matching `COPYRIGHT-library.html` and `Unicode-3.0.txt` files.

## Configure and run

The example contains every default. From the repository, copy it once. Keep an existing file if you already manage it with a dotfile tool.

```sh
dir="${XDG_CONFIG_HOME:-$HOME/.config}/syschime"
mkdir -p "$dir"
test -e "$dir/config.toml" || cp config.toml "$dir/config.toml"
syschime --check-config
syschime --test-notification
```

Start a notification server such as SwayNotificationCenter (`swaync`) in the same session before testing desktop delivery. If you only use a script, set `desktop = false` and provide its absolute path first. `--test-notification` sends a real `syschime.test` event without starting any monitors.

Run `syschime` in the foreground, or start it from niri with `spawn-at-startup "syschime"`. If you installed the user unit, you can use systemd **instead**:

```sh
systemctl --user daemon-reload
systemctl --user enable --now syschime.service
journalctl --user -u syschime.service -b
```

The unit starts automatically with `graphical-session.target`. If your compositor does not start that target, use its startup command instead. To stop using the unit, run `systemctl --user disable --now syschime.service`.

For a different file use `syschime --config /path/to/config.toml --check-config` and pass the same `--config` when starting. Restart after editing. Status 0 means success, 2 means invalid arguments or configuration, and 1 means a runtime failure, including a failed test delivery. The running daemon reports delivery failures on stderr and continues monitoring. A fatal source error, such as a lost system bus, ends the process. The systemd unit restarts it on runtime failure, not on configuration errors.

### Configuration rules

See [config.toml](config.toml) for the complete schema. Syschime reads `$XDG_CONFIG_HOME/syschime/config.toml` or `~/.config/syschime/config.toml` if the base directory is unset or relative. A missing default file is equivalent to an empty file. Each omitted field produces a warning and uses its default. An explicitly requested file must be readable.

Unknown keys at any depth, duplicate keys, wrong types and invalid values stop startup before any source or output runs. Enable at least one source and one output. Battery thresholds are integer percentages with `0 <= critical < low < full <= 100`. The output timeout is 1–60 seconds. It does not control how long a notification stays visible.

### Script interface

Set `delivery.script` to an absolute path to a trusted executable file. Use an empty string to disable it. Syschime passes four positional arguments, with no shell expansion and no input on stdin:

1. Event identifier, for example `battery.critical`.
2. Title.
3. Message body.
4. Urgency: `normal` or `critical`.

For example, save this as an executable file with a shebang to print event types and urgency to the terminal or journal:

```sh
#!/bin/sh
printf '%s: %s\n' "$4" "$1"
```

Use `chmod +x` on the file. Do not enter a command line, arguments, `~` or `$HOME` in `script`. The hook runs with your permissions. Treat all text as untrusted; quote arguments and never evaluate them as commands. Notifications and hook arguments may contain SSIDs, IP addresses and device names. Keep hooks short and in the foreground. An overdue hook and descendants in its process group are terminated. Both outputs are attempted independently for each event. Events are not persisted or replayed.

## Event sources and limits

Each switch in `[sources]` controls one subscription. Disable sources you do not use. Syschime has no periodic state checks. The services it listens to may perform their own checks. No system service needs to run as part of syschime itself.

- **`hardware` — udev.** Physical USB add/remove and reported changes to authorization or configuration. Whole disks and media changes are distinct from partitions and mount events. Storage-only USB parents are suppressed when udev identifies them. Composite hardware can produce more than one meaningful event. Also covers PCI hotplug, joystick input nodes (including controllers behind a receiver), non-USB Bluetooth controllers and reported rfkill changes. Firmware switches that produce no kernel event are invisible.
- **`network` — NetworkManager.** Physical Ethernet carrier, Wi-Fi association, activation and failures, DHCPv4/v6 configuration, IPv4/v6 addresses and global connectivity. A link alone does not mean Internet access. Connectivity is NetworkManager's assessment, including captive portal and limited states. Check its connectivity-check configuration if results are missing. Syschime makes no additional requests to the Internet.
- **`bluetooth` — BlueZ.** Adapter state, device connection and pairing changes, and disconnect errors on BlueZ versions that publish reasons. A passive observer cannot see a private error reply to another client's pairing request. Discovery and signal strength changes are not notifications.
- **`power` — UPower.** Laptop and peripheral batteries exposed by UPower, not an aggregate plus each individual battery. A wireless device must expose its battery to the system. Some devices report coarse levels instead of percentages. UPower warnings and explicit empty/full states also count. Critical and empty readings can trigger alerts at startup. Ordinary startup snapshots do not generate a list of connected devices.

Service restarts cause a new snapshot, not an event history replay. Changes while a service is unavailable or while its state is being read may not be visible. Battery alerts rearm after a two-percentage-point recovery where precise levels are available. DHCP renewals with unchanged options do not produce a new notification.

### Event identifiers

The full identifier is the prefix followed by a dot and one suffix from its row.

| Prefix | Suffixes |
| --- | --- |
| `usb` | `added`, `removed`, `changed` |
| `storage` | `added`, `removed`, `media_changed` |
| `hardware` | `joystick_added`, `joystick_removed`, `bluetooth_added`, `bluetooth_removed`, `pci_added`, `pci_removed`, `rfkill_changed` |
| `network` | `connectivity`, `device.activated`, `device.failed`, `ethernet.carrier_up`, `ethernet.carrier_down`, `wifi.associated`, `wifi.disassociated`, `dhcp.acquired`, `dhcp.changed`, `dhcp.lost`, `ip.assigned`, `ip.lost` |
| `bluetooth` | `adapter.added`, `adapter.removed`, `adapter.powered_on`, `adapter.powered_off`, `connected`, `disconnected`, `paired`, `unpaired`, `device.removed`, `error` |
| `battery` | `low`, `critical`, `empty`, `full` |
| `syschime` | `test` |

Use identifiers, not display text, in scripts. See [CHANGELOG.md](CHANGELOG.md) for the compatibility and deprecation policy.

## Verification

Run `cargo test --locked` with `dbus-daemon` available. From a project checkout, `make check` also checks formatting and runs Clippy. Automated tests must not change the host's network, devices or power settings.

On a real system, start in the foreground with the example hook. Check one source at a time:

1. Insert and safely remove a USB drive. Expect disk events, not one notification per partition. Try a non-storage USB device and a hardware radio or controller switch.
2. Compare Ethernet carrier or Wi-Fi association with DHCP, address and connectivity updates. A captive network should not be reported as full Internet access unless NetworkManager reports it that way.
3. Pair, connect and disconnect a Bluetooth device. Check whether `upower -e` lists its battery. Compare charging transitions with `upower --monitor-detail`. Test low thresholds by adjusting the configuration, not by draining a battery to zero.
4. Restart syschime and check for duplicate alerts. Disable the hook and repeat `--test-notification` with your notification daemon. Disable overlapping notifications from other applets if needed.

## Development and authorship

Kirill Belousov conceived Syschime and defines its requirements and release decisions. AI coding agents work on architecture, implementation, automated tests, code review and documentation under his direction. Agent reviews and automated checks do not replace testing on physical hardware.

See [RELEASING.md](https://github.com/cyrmax/syschime/blob/main/RELEASING.md) for version tags, release assets and the stable and Git AUR recipes. These tools are not required to build or test the application.

## License

Syschime is licensed under the [Apache License 2.0](LICENSE). See [NOTICE](NOTICE) for attribution and [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES) for dependency licenses. Binary distributors should also include the Rust standard library notices for their toolchain, as `make install` does. The Arch packaging recipes and their helper scripts in `packaging/arch/` are separately licensed under [0BSD](https://github.com/cyrmax/syschime/blob/main/packaging/arch/LICENSE). That exception does not change the license of the application they build.
