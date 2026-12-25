<!-- SPDX-FileCopyrightText: 2026 Kirill Belousov -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Syschime

Syschime is a small Linux utility that lets you know when you plug in a USB device, connect Bluetooth headphones, lose your network connection, plug in or unplug external power, or run low on battery.

Syschime works with your existing notification daemon, such as swaync, rather than replacing it.
You can have it run a script for each event instead, or use both.

## Why I wrote it

I'm blind, and I have quite a few little USB dongles that feel more or less identical.

Is this the receiver for my keyboard?
Which keyboard?
Or is it the one for my headphones?
Maybe it's a Wi-Fi adapter.
Or a hardware license key for some ancient piece of software.

Sometimes I'd just like to plug the thing in and have my screen reader tell me what it is.

I use niri with swaync and no desktop environment.
To get all the notifications I wanted, I would have needed batsignal, nm-applet, blueman-applet, udiskie and probably a few other utilities.
I didn't really need most of what those programs do.
I just wanted the notifications.

So I wrote Syschime.
Now I have one small program and one config file.
I use chezmoi to keep that file under version control along with the rest of my dotfiles.

I wanted to keep memory use low and save battery power, so Syschime listens for events from udev and D-Bus instead of periodically checking on your devices.

And yes, it's written in Rust.

## Resource usage

I started Syschime 0.1.0 on my laptop, waited 15 seconds and measured resource use for six minutes.
I sampled its resident memory (RSS) every two seconds and saw a maximum of 7.03 MiB.

I spent the middle two minutes plugging in and unplugging USB devices, including a flash drive, a headset receiver and an LTE modem.
My logging script recorded 25 events over the whole run.

Syschime used about 30 ms of CPU time while I was swapping devices, compared with 2.1 ms in the two minutes before and 1.6 ms in the two minutes after.
These figures cover only Syschime, not the logging script or the notification daemon.

## Install

Syschime runs as your user on Wayland or X11, with or without a desktop environment or system tray.
For desktop notifications, you'll need a notification daemon running in the same session.
Syschime uses NetworkManager for network events, BlueZ for Bluetooth and UPower for external power and batteries.
You only need the services for the [sources you want to monitor](#choose-what-to-monitor).

Choose [Arch Linux](#arch-linux) for a package that includes a systemd user service, or [Cargo](#cargo) to install just the binary.
Both methods start from a local checkout.
If you don't have one yet, install Git first, then run:

```sh
git clone https://github.com/cyrmax/syschime.git
cd syschime
```

### Arch Linux

Install `base-devel` and use an ordinary user account for the build.
You only need elevated privileges to install dependencies and the package.

From the repository root, go to the directory containing the package recipe:

```sh
cd packaging/arch
```

**Keep `PKGBUILD` in `packaging/arch`.**
The `-C` option deletes the build's `src/` directory, which would be the Rust source directory if you moved the recipe to the repository root.

Once you're in `packaging/arch`, build and install the package:

```sh
makepkg -Csi
```

If you've edited the sources since building the same version, use `makepkg -Cfsi` to force a rebuild instead of reinstalling the old package.
The package leaves your configuration alone and doesn't enable the service.

### Cargo

Install stable Rust with Cargo, a C toolchain, pkg-config and the libudev development files (`libudev-dev` on Debian).
From the repository root, run:

```sh
cargo install --locked --path .
```

Make sure Cargo's binary directory (usually `~/.cargo/bin`) is on your `PATH`.

## Try it

If you already have a Syschime configuration, keep it and skip the copy step.
Otherwise, start with [config.toml](config.toml), which shows all the defaults.

The commands below assume the usual configuration directory.
If you've set `XDG_CONFIG_HOME` to an absolute path, use that directory instead of `~/.config`.

```sh
mkdir -p ~/.config/syschime
```

If you installed the Arch package, copy the installed example:

```sh
cp -i /usr/share/doc/syschime/config.toml ~/.config/syschime/
```

If you installed with Cargo, copy it from the repository root instead:

```sh
cp -i config.toml ~/.config/syschime/
```

For desktop notifications, start your notification daemon now.
If you only want to [run a script](#run-a-script), set `desktop = false` and enter the script's absolute path under `[delivery]` before testing.

Check the configuration:

```sh
syschime --check-config
```

You should see `Configuration is valid.`
Now send a real test event to every output you've enabled:

```sh
syschime --test-notification
```

Look for a notification titled “Syschime test notification” or check that your script received `syschime.test`.
This command exits without starting any monitors.

To listen for changes, run Syschime in the foreground and try plugging in a USB device:

```sh
syschime
```

Syschime uses the device name Linux provides, so two identical receivers may still be hard to tell apart.
Press Ctrl+C to stop.

## Start at login

Run just one instance per session.
For example, in niri you can add this line to your compositor configuration:

```kdl
spawn-at-startup "syschime"
```

If you installed the systemd user service and your desktop starts `graphical-session.target`, you can use systemd **instead**:

```sh
systemctl --user daemon-reload
systemctl --user enable --now syschime.service
```

To read the log for this boot:

```sh
journalctl --user -u syschime.service -b
```

Before switching back to compositor startup, stop and disable the service:

```sh
systemctl --user disable --now syschime.service
```

## Choose what to monitor

Set any entry under `[sources]` to `false` to turn it off.
If a service is missing, Syschime waits for it while the other monitors keep working.
For UPower, it also asks D-Bus to start the service once.

Syschime normally reports changes, not a list of everything already connected at startup.
When a service restarts, Syschime reads its current state again.
It can miss changes while the service is down or while reading that state.

### Hardware (`hardware`)

Syschime listens to udev for USB connections, disconnections and changes in authorization or configuration.
When udev identifies a USB device as storage only, Syschime reports the disk rather than announcing the same drive twice.
You won't get a notification for every partition or mount, and Syschime doesn't mount drives for you.
It also reports media changes, for example when you insert a disc.

A device with several functions can produce several events.
Syschime also recognizes joysticks behind a receiver, PCI hotplug, non-USB Bluetooth controllers and radio switch changes reported through rfkill.
A firmware switch that produces no kernel event is invisible to Syschime.

### Network (`network`)

With NetworkManager, you can tell the difference between plugging in an Ethernet cable, joining Wi-Fi, getting an IP address and reaching the Internet.
Syschime reports connection activation and failures, IPv4 and IPv6 address changes and DHCPv4 and DHCPv6 configuration changes.
Renewing a lease with unchanged options doesn't trigger another notification.

NetworkManager decides whether access is full, limited or behind a captive portal.
If those reports are missing, check whether NetworkManager's connectivity checks are enabled.
Syschime doesn't probe the Internet or scan for Wi-Fi networks itself.

If you use another network manager, disable this source rather than starting a second one.

### Bluetooth (`bluetooth`)

BlueZ reports adapter, connection and pairing changes.
Some versions also report why a device disconnected.
Syschime can't see private replies to another program's pairing requests, so it can't report every pairing error.
It ignores discovery and signal strength changes.

### External power and batteries (`power`)

Syschime reports when the first external power supply comes online or the last one goes offline, even if the battery is full or charging is paused.
Switching between supplies without losing external power does not trigger an alert.
Startup and reconnecting to UPower do not announce the current power source.

These alerts depend on the line power devices that UPower reports, not on whether the battery is charging.
For example, plugging in a USB-C adapter that the system does not report as supplying power does not trigger an alert.
An alert includes the combined system battery percentage when UPower provides it, or no percentage if it is unavailable or the computer has no battery.

Battery threshold alerts still report individual laptop and peripheral batteries that UPower knows about, not the combined charge.
If your headphones don't show up in `upower -e`, Syschime can't monitor their battery.
Some devices report only broad levels such as “low” or “full”.

Under `[battery]`, use whole percentages from 0 to 100.
Set `critical` below `low` and `low` below `full`.

When a battery reports a usable percentage, Syschime uses `low` for low battery alerts.
UPower's `Critical` and `Action` warnings can still trigger a critical alert above `critical`, for example when little battery time remains.
Without a usable percentage, Syschime uses UPower's broad battery levels and warnings instead.
Syschime also recognizes explicit empty or full readings.
A critical or empty battery can trigger a warning as soon as Syschime starts.

When precise readings are available, the charge has to move two percentage points back from a threshold before the same threshold alert can repeat.
For example, with `low = 15`, the charge must recover to 17% before falling back to 15% triggers another low alert.
If UPower triggers a critical alert early, its warning must clear and the charge must rise two percentage points from the lowest reading since the alert, to at least two points above `critical`, before another critical alert can occur.
If the lowest reading was above 98%, a rise to 100% is enough.
Plugging in and unplugging external power without that recovery does not repeat the alert.

## Run a script

Set `script` under `[delivery]` to the absolute path of a trusted executable file.
Set `script` to an empty string to disable it.
Syschime runs the file directly with your permissions, so don't enter a command line, arguments, `~` or `$HOME`.

Your script gets four arguments and no input on stdin:

1. `$1`: event identifier, such as `battery.critical`.
2. `$2`: notification title.
3. `$3`: message body.
4. `$4`: urgency, either `normal` or `critical`.

To see what arrives, save this as `show-event`:

```sh
#!/bin/sh
printf '%s: %s\n' "$4" "$1"
```

Make the file executable with `chmod +x show-event`.
Replace the `script` line under `[delivery]` with the path to your file, for example:

```toml
script = '/home/alex/show-event'
```

Run `syschime --test-notification`.
You should see `normal: syschime.test` in your terminal.

### Match the identifier, not the title

Suppose you have a command called `play-alert` that plays a sound.
Matching the title is fragile because the wording may change between releases:

```sh
if [ "$2" = "Battery critical" ]; then
    play-alert
fi
```

Use the stable identifier instead:

```sh
if [ "$1" = "battery.critical" ]; then
    play-alert
fi
```

Notifications and script arguments can contain device names, Wi-Fi network names and IP addresses.
Quote arguments and never evaluate their contents as commands.

### Delivery and timeouts

Keep scripts in the foreground.
If a script exceeds `delivery.timeout_seconds` (1–60 seconds), Syschime terminates it and its descendants in the same process group.

The timeout applies separately to each output, not to how long a notification stays visible.
Syschime tries both outputs selected for an event even if one fails.
Each output handles events in order, so a slow script normally won't delay desktop notifications and vice versa.
If either queue fills up, both outputs can fall behind.
Syschime doesn't save events to disk or replay them after a restart.
If it can't confirm cleanup after a script fails, it stops starting scripts until you restart Syschime.

### Choose which events each output receives

Under `[delivery]`, set `desktop_exclude` to hide specific desktop notifications and `script_exclude` to skip specific calls to your script.
Both lists are empty by default, so each enabled output receives every event from enabled sources.

For example, set these lists in your existing `[delivery]` section to hide DHCP and IP address details on the desktop while still passing them to your script:

```toml
desktop_exclude = [
    'network.dhcp.acquired',
    'network.dhcp.changed',
    'network.dhcp.lost',
    'network.ip.assigned',
    'network.ip.lost',
]
script_exclude = []
```

Use [exact event identifiers](#event-identifiers), not titles, prefixes or wildcards.
Unknown or repeated identifiers in a list are configuration errors.
`syschime.test` cannot be excluded: `--test-notification` always tries every enabled output.

### Event identifiers

Join a prefix and suffix with a dot, for example `network.wifi.associated`.
New identifiers can appear in any release, so let your script ignore events it doesn't recognize.

| Prefix | Suffixes |
| --- | --- |
| `usb` | `added`, `removed`, `changed` |
| `storage` | `added`, `removed`, `media_changed` |
| `hardware` | `joystick_added`, `joystick_removed`, `bluetooth_added`, `bluetooth_removed`, `pci_added`, `pci_removed`, `rfkill_changed` |
| `network` | `connectivity`, `device.activated`, `device.failed`, `ethernet.carrier_up`, `ethernet.carrier_down`, `wifi.associated`, `wifi.disassociated`, `dhcp.acquired`, `dhcp.changed`, `dhcp.lost`, `ip.assigned`, `ip.lost` |
| `bluetooth` | `adapter.added`, `adapter.removed`, `adapter.powered_on`, `adapter.powered_off`, `connected`, `disconnected`, `paired`, `unpaired`, `device.removed`, `error` |
| `power` | `external_connected`, `external_disconnected` |
| `battery` | `low`, `critical`, `empty`, `full` |
| `syschime` | `test` |

## Configuration and troubleshooting

Syschime reads `$XDG_CONFIG_HOME/syschime/config.toml`, falling back to `~/.config/syschime/config.toml` if `XDG_CONFIG_HOME` is unset or relative.
A missing default file counts as an empty file.
Syschime warns about each missing field and uses its default.

If you use a different file, pass its path to `--config`.
Check it first:

```sh
syschime --config /path/to/config.toml --check-config
```

If the check succeeds, start Syschime with the same file:

```sh
syschime --config /path/to/config.toml
```

An explicitly selected file must be readable.
Unknown or duplicate keys, wrong types and invalid values stop startup before any monitor or output runs.
Enable at least one source and one output.
Restart Syschime after editing the file.

### Exit codes

- `0`: success.
- `1`: runtime failure, including a failed test notification.
- `2`: invalid arguments or configuration.

During normal operation, Syschime reports delivery failures on stderr and keeps listening.
A fatal error such as losing the system bus stops the process.
The systemd service restarts it after a runtime failure, but not after a configuration error.

See the [compatibility policy](CHANGELOG.md#compatibility-policy) for details on changes to configuration and script interfaces.

## Development

I develop Syschime with the help of AI coding agents.
The project is still young, and I'm particularly interested in feedback from people using it on different laptops, peripherals and desktop setups.

### Build and test

From the repository root, run `cargo build` for a development build or `cargo build --release --locked` for an optimized binary in `target/release/syschime`.

With `dbus-daemon` installed, run `cargo test --locked`.
To check formatting and run Clippy as well, use `make check`.
The D-Bus tests use a private bus.

### Try it on your hardware

Run Syschime in the foreground with the [example script](#run-a-script) so you can see the event identifiers.
If another applet also sends notifications, check which program sent each one.

- Insert and safely remove a USB drive and check for disk events rather than one event per partition.
- Try a non-storage USB device, a controller or a hardware radio switch.
- Compare Ethernet or Wi-Fi events with DHCP, address and connectivity changes reported by NetworkManager.
- Pair, connect and disconnect a Bluetooth device and check the order of the events.
- Compare battery alerts with `upower --monitor-detail`.
  Test low thresholds by adjusting the configuration, not by draining a battery to zero.
- With `upower --monitor-detail` running, unplug and reconnect the laptop's power supply and check for one Syschime event in each direction.
  If a power event is missing, check whether UPower reports a change to `online` on a line power device.
- Restart Syschime and check for unexpected duplicate alerts.
- Disable the script and repeat `--test-notification` with desktop notifications enabled.

For package builds, staged installations, version tags and AUR recipes, see [RELEASING.md](https://github.com/cyrmax/syschime/blob/main/RELEASING.md).

## License

Syschime is licensed under the [Apache License 2.0](LICENSE).
See [NOTICE](NOTICE) for attribution and [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES) for dependency licenses.
Binary distributors should include the Rust standard library notices for their toolchain, as `make install` does.

The Arch recipes and their helper scripts in `packaging/arch/` use the [0BSD license](https://github.com/cyrmax/syschime/blob/main/packaging/arch/LICENSE).
This applies to the packaging files, not to Syschime itself.
