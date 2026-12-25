// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::{
    collections::HashMap, fs, os::unix::fs::symlink, path::Path, process::Stdio, time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use futures_util::{StreamExt, TryStreamExt};
use rustix::process::{Pid, Signal, kill_process};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};
use zbus::{
    Connection, Message, MessageStream,
    connection::Builder,
    fdo::{DBusProxy, ManagedObjects},
    message::Type,
    zvariant::{OwnedObjectPath, OwnedValue, Str, Value},
};

const WAIT: Duration = Duration::from_secs(8);
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATION_PATH: &str = "/org/freedesktop/Notifications";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BLUEZ: &str = "org.bluez";
const DEVICE: &str = "org.bluez.Device1";
const HEADSET: &str = "/org/bluez/hci0/dev_00_00_00_00_00_01";
const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const BATTERY: &str = "/org/freedesktop/UPower/devices/battery_BAT0";
const BATTERY_INTERFACE: &str = "org.freedesktop.UPower.Device";
const DISPLAY_DEVICE: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const AC: &str = "/org/freedesktop/UPower/devices/line_power_AC";
const USB_C: &str = "/org/freedesktop/UPower/devices/line_power_USB";
const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";

type Properties = HashMap<String, OwnedValue>;

struct Peer {
    conn: Connection,
    incoming: MessageStream,
}

impl Peer {
    async fn connect(address: &str) -> Result<Self> {
        let conn = Builder::address(address)?.build().await?;
        let incoming = MessageStream::from(&conn);
        Ok(Self { conn, incoming })
    }

    async fn call(&mut self, path: &str, interface: &str, member: &str) -> Result<Message> {
        let next = async {
            while let Some(message) = self.incoming.try_next().await? {
                if message.message_type() == Type::MethodCall {
                    return Ok(message);
                }
            }
            Err(anyhow!("mock D-Bus connection closed"))
        };
        let message = timeout(WAIT, next)
            .await
            .with_context(|| format!("waiting for {interface}.{member} on {path}"))??;
        let header = message.header();
        ensure!(
            header.path().map(|value| value.as_str()) == Some(path)
                && header.interface().map(|value| value.as_str()) == Some(interface)
                && header.member().map(|value| value.as_str()) == Some(member),
            "expected {interface}.{member} on {path}, got {header:?}"
        );
        Ok(message)
    }
}

struct Mock {
    system_address: String,
    system: Peer,
    desktop: Peer,
}

impl Mock {
    async fn connect(system_address: String, session_address: &str, service: &str) -> Result<Self> {
        let system = Peer::connect(&system_address).await?;
        system.conn.request_name(service).await?;
        let desktop = Peer::connect(session_address).await?;
        desktop.conn.request_name(NOTIFICATIONS).await?;
        Ok(Self {
            system_address,
            system,
            desktop,
        })
    }

    async fn replace_service(&mut self, name: &str) -> Result<()> {
        let replacement = Peer::connect(&self.system_address).await?;
        let bus = DBusProxy::new(&replacement.conn).await?;
        let mut lost = bus
            .receive_name_owner_changed_with_args(&[(0, name), (2, "")])
            .await?;
        // Wait for the bus to retire the old owner before the replacement claims the name.
        self.system.conn.clone().close().await?;
        timeout(WAIT, lost.next())
            .await
            .with_context(|| format!("waiting for {name} owner loss"))?
            .context("name owner loss stream closed")?;
        replacement.conn.request_name(name).await?;
        self.system = replacement;
        Ok(())
    }

    async fn change(&self, path: &str, interface: &str, changed: Properties) -> Result<()> {
        self.properties_changed(path, interface, changed, &[]).await
    }

    async fn properties_changed(
        &self,
        path: &str,
        interface: &str,
        changed: Properties,
        invalidated: &[&str],
    ) -> Result<()> {
        self.system
            .conn
            .emit_signal(
                None::<&str>,
                path,
                PROPERTIES,
                "PropertiesChanged",
                &(interface, changed, invalidated),
            )
            .await?;
        Ok(())
    }

    async fn upower_paths(&mut self, paths: &[&str]) -> Result<()> {
        let call = self
            .system
            .call(UPOWER_PATH, UPOWER, "EnumerateDevices")
            .await?;
        let paths = paths
            .iter()
            .map(|&path| OwnedObjectPath::try_from(path))
            .collect::<zbus::zvariant::Result<Vec<_>>>()?;
        self.system.conn.reply(&call.header(), &paths).await?;
        Ok(())
    }

    async fn upower_properties(&mut self, path: &str) -> Result<Message> {
        let call = self.system.call(path, PROPERTIES, "GetAll").await?;
        ensure!(
            call.body().deserialize::<&str>()? == BATTERY_INTERFACE,
            "GetAll requested the wrong UPower device interface"
        );
        Ok(call)
    }

    async fn upower_device(&mut self, path: &str, properties: Properties) -> Result<()> {
        let call = self.upower_properties(path).await?;
        self.system.conn.reply(&call.header(), &properties).await?;
        Ok(())
    }

    async fn upower_topology_changed(&self, signal: &str, path: &str) -> Result<()> {
        self.system
            .conn
            .emit_signal(
                None::<&str>,
                UPOWER_PATH,
                UPOWER,
                signal,
                &(OwnedObjectPath::try_from(path)?,),
            )
            .await?;
        Ok(())
    }

    async fn notification(&mut self, title: &str, text: &str, urgency: u8) -> Result<()> {
        let message = self
            .desktop
            .call(NOTIFICATION_PATH, NOTIFICATIONS, "Notify")
            .await
            .with_context(|| format!("expect notification {title:?}"))?;
        let body = message.body();
        // zbus's parsed signature normalizes top-level arguments and a single struct.
        // Inspect the aligned header field (code 8, variant of signature) as sent.
        let raw = message.data().bytes();
        let header = &raw[16..raw.len() - body.len()];
        ensure!(
            header.chunks(8).enumerate().any(
                |(index, _)| header[index * 8..].starts_with(b"\x08\x01g\0\x0dsusssasa{sv}i\0")
            ),
            "expected Notify wire signature susssasa{{sv}}i, parsed {:?}",
            body.signature()
        );
        type Notify<'a> = (
            &'a str,
            u32,
            &'a str,
            &'a str,
            &'a str,
            Vec<&'a str>,
            HashMap<&'a str, Value<'a>>,
            i32,
        );
        let (app, replace, icon, actual_title, actual_text, actions, hints, expires): Notify<'_> =
            body.deserialize()?;
        ensure!(
            (app, replace, icon, actions.as_slice(), expires) == ("syschime", 0, "", &[], -1),
            "unexpected Notify metadata: {app:?}, {replace}, {icon:?}, {actions:?}, {expires}"
        );
        ensure!(
            (actual_title, actual_text) == (title, text),
            "expected Notify ({title:?}, {text:?}), got ({actual_title:?}, {actual_text:?})"
        );
        ensure!(
            hints.get("urgency") == Some(&Value::U8(urgency)),
            "expected Notify urgency byte {urgency} for {title:?}, got {hints:?}"
        );
        self.desktop.conn.reply(&message.header(), &1_u32).await?;
        Ok(())
    }
}

async fn stop(child: &mut Child) -> Result<()> {
    timeout(WAIT, child.kill())
        .await
        .context("kill and reap child")??;
    Ok(())
}

async fn run(
    source: &str,
    service: &str,
    scenario: impl AsyncFnOnce(&mut Mock) -> Result<()>,
) -> Result<()> {
    run_with_delivery(
        source,
        service,
        "desktop = true\nscript = ''\ntimeout_seconds = 5\ndesktop_exclude = []\nscript_exclude = []\n",
        scenario,
    )
    .await
    .map(|_| ())
}

async fn run_with_delivery(
    source: &str,
    service: &str,
    delivery: &str,
    scenario: impl AsyncFnOnce(&mut Mock) -> Result<()>,
) -> Result<String> {
    let dir = tempfile::tempdir()?;
    let config = dir.path().join("dbus.conf");
    // No service activation directories or host policy. The daemon creates a unique socket.
    fs::write(
        &config,
        r#"<busconfig>
      <type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>
      <policy context="default">
        <allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>
      </policy>
    </busconfig>"#,
    )?;
    with_bus(&config, async |system_address| {
        with_bus(&config, async |session_address| {
            let mut mock = timeout(
                WAIT,
                Mock::connect(system_address, &session_address, service),
            )
            .await
            .context("registering private D-Bus services")??;
            exercise(
                dir.path(),
                &session_address,
                source,
                delivery,
                &mut mock,
                scenario,
            )
            .await
        })
        .await
        .context("private session bus")
    })
    .await
    .context("private system bus")
}

async fn with_bus<T>(config: &Path, run: impl AsyncFnOnce(String) -> Result<T>) -> Result<T> {
    let mut daemon = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .args(["--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start private dbus-daemon")?;
    let result = async {
        let mut address = String::new();
        let stdout = daemon.stdout.take().context("missing dbus-daemon stdout")?;
        timeout(WAIT, BufReader::new(stdout).read_line(&mut address))
            .await
            .context("waiting for private dbus-daemon address")??;
        let address = address.trim();
        ensure!(
            !address.is_empty(),
            "private dbus-daemon exited without an address"
        );
        run(address.to_owned()).await
    }
    .await;
    finish(
        result,
        stop(&mut daemon).await.context("stop private dbus-daemon"),
    )
}

fn finish<T>(result: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("cleanup also failed: {cleanup:#}")))
        }
        (result, cleanup) => result.and_then(|value| cleanup.map(|()| value)),
    }
}

async fn exercise(
    dir: &Path,
    session_address: &str,
    source: &str,
    delivery: &str,
    mock: &mut Mock,
    scenario: impl AsyncFnOnce(&mut Mock) -> Result<()>,
) -> Result<String> {
    let config = dir.join("config.toml");
    fs::write(
        &config,
        format!(
            "[sources]\nhardware = false\nbluetooth = {}\npower = {}\nnetwork = {}\n\
             [battery]\ncritical = 5\nlow = 15\nfull = 100\n\
             [delivery]\n{delivery}",
            source == "bluetooth",
            source == "power",
            source == "network"
        ),
    )?;
    let log = dir.join("syschime.stderr");
    let mut child = Command::new(env!("CARGO_BIN_EXE_syschime"))
        .arg("--config")
        .arg(config)
        .env("DBUS_SESSION_BUS_ADDRESS", session_address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &mock.system_address)
        .stderr(fs::File::create(&log)?)
        .kill_on_drop(true)
        .spawn()
        .context("start syschime")?;
    let result = tokio::select! {
        result = timeout(3 * WAIT, scenario(mock)) => result.context("exercise private D-Bus scenario").and_then(|result| result),
        status = child.wait() => match status {
            Ok(status) => Err(anyhow!("syschime exited during the D-Bus scenario: {status}")),
            Err(error) => Err(error).context("wait for syschime during the D-Bus scenario"),
        },
    };
    let result = match result {
        Ok(()) => shutdown(&mut child).await,
        Err(error) => Err(error),
    };
    let result = if result.is_err() {
        finish(result, stop(&mut child).await.context("stop syschime"))
    } else {
        result
    };
    result.with_context(|| {
        format!(
            "{source} syschime stderr: {}",
            fs::read_to_string(&log).unwrap_or_else(|error| error.to_string())
        )
    })?;
    fs::read_to_string(log).context("read syschime stderr")
}

async fn shutdown(child: &mut Child) -> Result<()> {
    let pid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(Pid::from_raw)
        .context("get syschime PID for SIGTERM")?;
    kill_process(pid, Signal::TERM).context("send SIGTERM to syschime")?;
    let status = timeout(WAIT, child.wait())
        .await
        .context("waiting for syschime after SIGTERM")??;
    ensure!(
        status.success(),
        "syschime exited with {status} after SIGTERM"
    );
    Ok(())
}

#[tokio::test]
async fn bluetooth_recovers_from_abandoned_snapshot_and_suppresses_duplicates() -> Result<()> {
    run("bluetooth", BLUEZ, async |mock| {
        let manager = "org.freedesktop.DBus.ObjectManager";
        mock.system.call("/", manager, "GetManagedObjects").await?;
        mock.replace_service(BLUEZ).await?;
        let baseline = mock
            .system
            .call("/", manager, "GetManagedObjects")
            .await
            .context("waiting for BlueZ to re-baseline after the interrupted call")?;
        let label = "<b>Δ & Headset</b>\n\u{1b}";
        let escaped = "&lt;b&gt;Δ &amp; Headset&lt;/b&gt;  ";
        let objects = ManagedObjects::from([(
            OwnedObjectPath::try_from(HEADSET)?,
            HashMap::from([(
                DEVICE.try_into()?,
                HashMap::from([
                    ("Alias".into(), Str::from(label).into()),
                    ("Connected".into(), false.into()),
                    ("Paired".into(), false.into()),
                ]),
            )]),
        )]);
        mock.system.conn.reply(&baseline.header(), &objects).await?;
        let connected = || HashMap::from([("Connected".into(), true.into())]);
        mock.change(HEADSET, DEVICE, connected()).await?;
        mock.notification("Bluetooth connected", escaped, 1).await?;

        // The next real transitions fence earlier duplicate signals from the same sender.
        // Any duplicate notification must arrive before the following expected notification.
        mock.change(HEADSET, DEVICE, connected()).await?;
        let paired = || HashMap::from([("Paired".into(), true.into())]);
        mock.change(HEADSET, DEVICE, paired()).await?;
        mock.notification("Bluetooth paired", escaped, 1).await?;
        mock.change(HEADSET, DEVICE, paired()).await?;
        mock.change(
            HEADSET,
            DEVICE,
            HashMap::from([("Connected".into(), false.into())]),
        )
        .await?;
        mock.notification("Bluetooth disconnected", escaped, 1)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_rejects_a_battery_snapshot_from_a_previous_owner_lifetime() -> Result<()> {
    for reuse_peer in [true, false] {
        run("power", UPOWER, async move |mock| {
            mock.upower_paths(&[AC, BATTERY]).await?;
            mock.upower_device(AC, line_power(true)).await?;
            let call = mock.upower_properties(BATTERY).await?;
            let replacement = if reuse_peer {
                None
            } else {
                Some(Peer::connect(&mock.system_address).await?)
            };
            mock.system.conn.release_name(UPOWER).await?;
            replacement
                .as_ref()
                .unwrap_or(&mock.system)
                .conn
                .request_name(UPOWER)
                .await?;
            mock.system
                .conn
                .reply(&call.header(), &battery(2, 5.0))
                .await?;
            if let Some(replacement) = replacement {
                mock.system = replacement;
            }
            mock.upower_paths(&[AC, BATTERY]).await?;
            mock.upower_device(AC, line_power(true)).await?;
            mock.upower_device(BATTERY, battery(2, 50.0)).await?;
            mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 15.0))
                .await?;
            mock.notification("Battery low", "Laptop battery: 15.0%", 1)
                .await
        })
        .await?;
    }
    Ok(())
}

const MOUSE: &str = "/org/freedesktop/UPower/devices/mouse";

#[tokio::test]
async fn upower_unavailable_peripheral_does_not_hide_startup_critical() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, BATTERY, MOUSE]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(BATTERY, battery(2, 5.0)).await?;
        let call = mock.upower_properties(MOUSE).await?;
        mock.system
            .conn
            .reply_error(&call.header(), "org.freedesktop.DBus.Error.NoReply", &())
            .await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_retries_unknown_supply_on_its_next_signal() -> Result<()> {
    run("power", UPOWER, async |mock| {
        let mouse = || Properties::from([("Type".into(), 5_u32.into())]);
        mock.upower_paths(&[AC, MOUSE]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(MOUSE, mouse()).await?;
        mock.change(AC, BATTERY_INTERFACE, online(false)).await?;
        mock.upower_paths(&[AC, MOUSE]).await?;
        mock.upower_device(AC, line_power(false)).await?;
        let call = mock.upower_properties(MOUSE).await?;
        mock.system
            .conn
            .reply_error(&call.header(), "org.freedesktop.DBus.Error.NoReply", &())
            .await?;
        mock.change(
            MOUSE,
            BATTERY_INTERFACE,
            Properties::from([("Percentage".into(), 69.0.into())]),
        )
        .await?;
        for _ in 0..2 {
            mock.upower_paths(&[AC, MOUSE]).await?;
            mock.upower_device(AC, line_power(false)).await?;
            mock.upower_device(MOUSE, mouse()).await?;
        }
        mock.upower_device(DISPLAY_DEVICE, Properties::new())
            .await?;
        mock.notification("External power disconnected", "", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_startup_snapshot_does_not_invert_queued_charge_changes() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        let call = mock.upower_properties(BATTERY).await?;
        for percent in [17.0, 5.0] {
            mock.change(
                BATTERY,
                BATTERY_INTERFACE,
                Properties::from([("Percentage".into(), OwnedValue::from(percent))]),
            )
            .await?;
        }
        mock.system
            .conn
            .reply(&call.header(), &battery(2, 5.0))
            .await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(3, 0.0))
            .await?;
        mock.notification("Battery empty", "Laptop battery: 0.0%", 2)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_reexport_during_restart_preserves_critical_history() -> Result<()> {
    restart_during_critical(true).await
}

#[tokio::test]
async fn upower_falling_charge_during_restart_cannot_rearm_critical() -> Result<()> {
    restart_during_critical(false).await
}

async fn restart_during_critical(reexport: bool) -> Result<()> {
    run("power", UPOWER, async move |mock| {
        let critical = |percent| {
            let mut props = battery(2, percent);
            props.insert("Serial".into(), Str::from("same").into());
            props.insert("WarningLevel".into(), 1_u32.into());
            props
        };
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(BATTERY, critical(5.0)).await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await?;
        mock.replace_service(UPOWER).await?;
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        let call = mock.upower_properties(BATTERY).await?;
        if reexport {
            mock.upower_topology_changed("DeviceAdded", BATTERY).await?;
        } else {
            for percent in [4.9, 4.8] {
                mock.change(
                    BATTERY,
                    BATTERY_INTERFACE,
                    Properties::from([("Percentage".into(), OwnedValue::from(percent))]),
                )
                .await?;
            }
        }
        mock.system
            .conn
            .reply(&call.header(), &critical(4.8))
            .await?;
        if reexport {
            mock.upower_device(BATTERY, critical(4.8)).await?;
        }
        mock.change(BATTERY, BATTERY_INTERFACE, battery(3, 0.0))
            .await?;
        mock.notification("Battery empty", "Laptop battery: 0.0%", 2)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_failed_percentage_read_cannot_rearm_critical() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        let mut critical = battery(2, 5.0);
        critical.insert("WarningLevel".into(), 1_u32.into());
        mock.upower_device(BATTERY, critical).await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await?;
        mock.properties_changed(
            BATTERY,
            BATTERY_INTERFACE,
            Properties::new(),
            &["Percentage"],
        )
        .await?;
        let call = mock.upower_properties(BATTERY).await?;
        mock.system
            .conn
            .reply_error(&call.header(), "org.freedesktop.DBus.Error.NoReply", &())
            .await?;
        mock.upower_topology_changed("DeviceAdded", MOUSE).await?;
        mock.upower_device(MOUSE, Properties::from([("Type".into(), 5_u32.into())]))
            .await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 5.0))
            .await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(3, 0.0))
            .await?;
        mock.notification("Battery empty", "Laptop battery: 0.0%", 2)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_rechecks_invalidated_charge_after_a_full_listener_queue() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(BATTERY, battery(2, 50.0)).await?;
        mock.properties_changed(
            BATTERY,
            BATTERY_INTERFACE,
            Properties::new(),
            &["Percentage"],
        )
        .await?;
        let call = mock.upower_properties(BATTERY).await?;
        for _ in 0..70 {
            mock.change(
                BATTERY,
                BATTERY_INTERFACE,
                Properties::from([("UpdateTime".into(), 1_u64.into())]),
            )
            .await?;
        }
        mock.system
            .conn
            .reply(&call.header(), &battery(2, 15.0))
            .await?;
        mock.upower_device(BATTERY, battery(2, 5.0)).await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_explicit_critical_survives_a_full_listener_queue() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(BATTERY, battery(2, 50.0)).await?;
        mock.properties_changed(
            BATTERY,
            BATTERY_INTERFACE,
            Properties::from([("Percentage".into(), 5.0.into())]),
            &["Model"],
        )
        .await?;
        let call = mock.upower_properties(BATTERY).await?;
        for _ in 0..70 {
            mock.change(
                BATTERY,
                BATTERY_INTERFACE,
                Properties::from([("UpdateTime".into(), 1_u64.into())]),
            )
            .await?;
        }
        mock.system
            .conn
            .reply(&call.header(), &battery(2, 5.0))
            .await?;
        mock.notification("Battery critical", "battery_BAT0: 5.0%", 2)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_model_read_does_not_overtake_charge_updates() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(BATTERY, battery(2, 20.0)).await?;
        mock.properties_changed(BATTERY, BATTERY_INTERFACE, Properties::new(), &["Model"])
            .await?;
        let call = mock.upower_properties(BATTERY).await?;
        for percent in [17.0, 5.0] {
            mock.change(
                BATTERY,
                BATTERY_INTERFACE,
                Properties::from([("Percentage".into(), OwnedValue::from(percent))]),
            )
            .await?;
        }
        mock.system
            .conn
            .reply(&call.header(), &battery(2, 5.0))
            .await?;
        mock.change(
            BATTERY,
            BATTERY_INTERFACE,
            Properties::from([
                ("Percentage".into(), 0.0.into()),
                ("State".into(), 3_u32.into()),
            ]),
        )
        .await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await?;
        mock.notification("Battery empty", "Laptop battery: 0.0%", 2)
            .await
    })
    .await
}

#[tokio::test]
async fn bluetooth_adapter_removal_disconnects_children_once_in_either_order() -> Result<()> {
    const MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
    const ADAPTER: &str = "org.bluez.Adapter1";
    const RADIO: &str = "/org/bluez/hci0";
    for parent_first in [true, false] {
        run("bluetooth", BLUEZ, async move |mock| {
            let call = mock.system.call("/", MANAGER, "GetManagedObjects").await?;
            let objects = ManagedObjects::from([
                (
                    OwnedObjectPath::try_from(RADIO)?,
                    HashMap::from([(ADAPTER.try_into()?, Properties::new())]),
                ),
                (
                    OwnedObjectPath::try_from(HEADSET)?,
                    HashMap::from([(
                        DEVICE.try_into()?,
                        Properties::from([
                            ("Connected".into(), true.into()),
                            ("Paired".into(), true.into()),
                            ("Alias".into(), Str::from("Headset").into()),
                        ]),
                    )]),
                ),
            ]);
            mock.system.conn.reply(&call.header(), &objects).await?;
            let mut removal = None;
            for parent in [parent_first, !parent_first] {
                let (path, interface) = if parent {
                    (RADIO, ADAPTER)
                } else {
                    (HEADSET, DEVICE)
                };
                mock.system
                    .conn
                    .emit_signal(
                        None::<&str>,
                        "/",
                        MANAGER,
                        "InterfacesRemoved",
                        &(OwnedObjectPath::try_from(path)?, vec![interface]),
                    )
                    .await?;
                if !parent && !parent_first {
                    removal = Some(mock.system.call(RADIO, PROPERTIES, "GetAll").await?);
                }
            }
            if let Some(call) = removal {
                // The path already belongs to a replacement when the old query returns.
                let interfaces = HashMap::from([(ADAPTER, Properties::new())]);
                mock.system
                    .conn
                    .emit_signal(
                        None::<&str>,
                        "/",
                        MANAGER,
                        "InterfacesAdded",
                        &(OwnedObjectPath::try_from(RADIO)?, interfaces),
                    )
                    .await?;
                mock.system
                    .conn
                    .reply(
                        &call.header(),
                        &Properties::from([("Powered".into(), true.into())]),
                    )
                    .await?;
            }
            mock.notification("Bluetooth disconnected", "Headset", 1)
                .await?;
            mock.notification("Bluetooth device removed", "Headset", 1)
                .await?;
            mock.notification("Bluetooth adapter removed", "hci0", 1)
                .await
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn bluetooth_removal_during_alias_read_preserves_the_explicit_edge() -> Result<()> {
    run("bluetooth", BLUEZ, async |mock| {
        let manager = "org.freedesktop.DBus.ObjectManager";
        let call = mock.system.call("/", manager, "GetManagedObjects").await?;
        let path = OwnedObjectPath::try_from(HEADSET)?;
        let headset = Properties::from([
            ("Connected".into(), false.into()),
            ("Name".into(), Str::from("Headset").into()),
        ]);
        let objects =
            ManagedObjects::from([(path.clone(), HashMap::from([(DEVICE.try_into()?, headset)]))]);
        mock.system.conn.reply(&call.header(), &objects).await?;
        mock.properties_changed(
            HEADSET,
            DEVICE,
            Properties::from([("Connected".into(), true.into())]),
            &["Alias"],
        )
        .await?;
        let call = mock.system.call(HEADSET, PROPERTIES, "GetAll").await?;
        mock.system
            .conn
            .emit_signal(
                None::<&str>,
                "/",
                manager,
                "InterfacesRemoved",
                &(path, vec![DEVICE]),
            )
            .await?;
        mock.system
            .conn
            .reply(
                &call.header(),
                &Properties::from([("Alias".into(), Str::from("Replacement").into())]),
            )
            .await?;
        mock.notification("Bluetooth connected", "Headset", 1)
            .await?;
        mock.notification("Bluetooth disconnected", "Headset", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn bluetooth_alias_read_preserves_explicit_connection_edges() -> Result<()> {
    run("bluetooth", BLUEZ, async |mock| {
        let call = mock
            .system
            .call(
                "/",
                "org.freedesktop.DBus.ObjectManager",
                "GetManagedObjects",
            )
            .await?;
        let headset = || {
            Properties::from([
                ("Alias".into(), Str::from("Headset").into()),
                ("Connected".into(), false.into()),
            ])
        };
        let objects = ManagedObjects::from([(
            OwnedObjectPath::try_from(HEADSET)?,
            HashMap::from([(DEVICE.try_into()?, headset())]),
        )]);
        mock.system.conn.reply(&call.header(), &objects).await?;
        let connected = |value: bool| Properties::from([("Connected".into(), value.into())]);
        mock.properties_changed(HEADSET, DEVICE, connected(true), &["Alias"])
            .await?;
        let call = mock.system.call(HEADSET, PROPERTIES, "GetAll").await?;
        mock.change(HEADSET, DEVICE, connected(false)).await?;
        mock.system.conn.reply(&call.header(), &headset()).await?;
        mock.notification("Bluetooth connected", "Headset", 1)
            .await?;
        mock.notification("Bluetooth disconnected", "Headset", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn network_connectivity_read_does_not_overtake_explicit_updates() -> Result<()> {
    run("network", NM, async |mock| {
        let baseline = mock.system.call(NM_PATH, PROPERTIES, "Get").await?;
        reply_connectivity(mock, &baseline, 1).await?;
        let devices = mock.system.call(NM_PATH, NM, "GetDevices").await?;
        mock.system
            .conn
            .reply(&devices.header(), &Vec::<OwnedObjectPath>::new())
            .await?;
        mock.properties_changed(NM_PATH, NM, Properties::new(), &["Connectivity"])
            .await?;
        let call = mock.system.call(NM_PATH, PROPERTIES, "Get").await?;
        for value in [2_u32, 4] {
            mock.change(
                NM_PATH,
                NM,
                Properties::from([("Connectivity".into(), value.into())]),
            )
            .await?;
        }
        reply_connectivity(mock, &call, 4).await?;
        mock.notification("Network connectivity", "Captive portal detected", 1)
            .await?;
        mock.notification("Network connectivity", "Full network connectivity", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_battery_thresholds_use_normal_and_critical_urgency() -> Result<()> {
    run("power", UPOWER, async |mock| {
        for _ in 0..2 {
            mock.upower_paths(&[BATTERY]).await?;
            mock.upower_device(BATTERY, battery(2, 50.0)).await?;
        }
        let mut early = battery(2, 19.0);
        early.insert("WarningLevel".into(), 3_u32.into());
        mock.change(BATTERY, BATTERY_INTERFACE, early).await?;

        // Test the configured boundaries, which must be inclusive.
        for (percentage, title, body, urgency) in [
            (15.0, "Battery low", "Laptop battery: 15.0%", 1),
            (5.0, "Battery critical", "Laptop battery: 5.0%", 2),
        ] {
            mock.change(
                BATTERY,
                BATTERY_INTERFACE,
                Properties::from([
                    ("Percentage".into(), OwnedValue::from(percentage)),
                    ("WarningLevel".into(), 1_u32.into()),
                ]),
            )
            .await?;
            mock.notification(title, body, urgency).await?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn upower_early_critical_survives_a_power_cycle_and_owner_restart() -> Result<()> {
    upower_early_critical_with_percentage(true).await
}

#[tokio::test]
async fn upower_early_critical_tracks_percentage_that_arrives_after_alert() -> Result<()> {
    upower_early_critical_with_percentage(false).await
}

async fn upower_early_critical_with_percentage(initial_percentage: bool) -> Result<()> {
    run("power", UPOWER, async |mock| {
        let at_19 = |state, warning: u32| {
            let mut props = battery(state, 19.0);
            props.insert("WarningLevel".into(), warning.into());
            props
        };
        let initial = |warning| {
            let mut props = at_19(2, warning);
            if !initial_percentage {
                props.remove("Percentage");
            }
            props
        };
        for _ in 0..2 {
            mock.upower_paths(&[AC, BATTERY]).await?;
            mock.upower_device(AC, line_power(false)).await?;
            mock.upower_device(BATTERY, initial(1)).await?;
        }
        mock.change(BATTERY, BATTERY_INTERFACE, initial(4)).await?;
        let body = if initial_percentage {
            "Laptop battery: 19.0%"
        } else {
            "Laptop battery"
        };
        mock.notification("Battery critical", body, 2).await?;
        if !initial_percentage {
            mock.change(BATTERY, BATTERY_INTERFACE, at_19(2, 4)).await?;
        }

        mock.change(BATTERY, BATTERY_INTERFACE, at_19(1, 1)).await?;
        mock.change(AC, BATTERY_INTERFACE, online(true)).await?;
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(DISPLAY_DEVICE, at_19(1, 1)).await?;
        mock.notification("External power connected", "Battery: 19.0%", 1)
            .await?;

        mock.replace_service(UPOWER).await?;
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(BATTERY, at_19(1, 1)).await?;

        mock.change(AC, BATTERY_INTERFACE, online(false)).await?;
        for _ in 0..2 {
            mock.upower_paths(&[AC, BATTERY]).await?;
            mock.upower_device(AC, line_power(false)).await?;
            mock.upower_device(BATTERY, at_19(2, 5)).await?;
        }
        mock.upower_device(DISPLAY_DEVICE, at_19(2, 5)).await?;
        mock.notification("External power disconnected", "Battery: 19.0%", 1)
            .await?;
        mock.change(BATTERY, BATTERY_INTERFACE, at_19(2, 5)).await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(3, 0.0))
            .await?;
        mock.notification("Battery empty", "Laptop battery: 0.0%", 2)
            .await
    })
    .await
}

fn line_power(online: bool) -> Properties {
    Properties::from([
        ("Type".into(), 1_u32.into()),
        ("Online".into(), online.into()),
    ])
}

fn battery(state: u32, percent: f64) -> Properties {
    Properties::from([
        ("Type".into(), 2_u32.into()),
        ("IsPresent".into(), true.into()),
        ("State".into(), state.into()),
        ("Percentage".into(), percent.into()),
        ("Model".into(), Str::from("Laptop battery").into()),
    ])
}

fn online(online: bool) -> Properties {
    Properties::from([("Online".into(), online.into())])
}

#[tokio::test]
async fn upower_stays_quiet_if_a_supply_swap_straddles_startup() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, BATTERY]).await?;
        let ac = mock.upower_properties(AC).await?;
        mock.upower_topology_changed("DeviceAdded", USB_C).await?;
        mock.system
            .conn
            .reply(&ac.header(), &line_power(false))
            .await?;
        mock.upower_device(BATTERY, battery(5, 80.0)).await?;
        // The offline confirmation and the queued addition see the new supply.
        mock.upower_paths(&[USB_C, AC, BATTERY]).await?;
        mock.upower_device(USB_C, line_power(true)).await?;
        mock.upower_device(USB_C, line_power(true)).await?;
        mock.upower_paths(&[USB_C, AC, BATTERY]).await?;
        mock.upower_device(USB_C, line_power(true)).await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 15.0))
            .await?;
        mock.notification("Battery low", "Laptop battery: 15.0%", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_confirms_offline_before_seeding_after_an_unknown_baseline() -> Result<()> {
    upower_confirms_offline_after_unknown_baseline(1).await
}

#[tokio::test]
async fn upower_unknown_device_type_does_not_seed_offline() -> Result<()> {
    upower_confirms_offline_after_unknown_baseline(0).await
}

async fn upower_confirms_offline_after_unknown_baseline(kind: u32) -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, Properties::from([("Type".into(), kind.into())]))
            .await?;
        mock.upower_device(BATTERY, battery(5, 80.0)).await?;

        mock.change(AC, BATTERY_INTERFACE, online(false)).await?;
        mock.upower_paths(&[AC, BATTERY]).await?;
        mock.upower_device(AC, line_power(false)).await?;
        mock.upower_device(BATTERY, battery(5, 80.0)).await?;
        mock.upower_paths(&[USB_C, AC, BATTERY]).await?;
        mock.upower_device(USB_C, line_power(true)).await?;

        mock.upower_topology_changed("DeviceAdded", USB_C).await?;
        mock.upower_device(USB_C, line_power(true)).await?;
        mock.upower_paths(&[USB_C, AC, BATTERY]).await?;
        mock.upower_device(USB_C, line_power(true)).await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 15.0))
            .await?;
        mock.notification("Battery low", "Laptop battery: 15.0%", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_stays_quiet_if_both_offline_samples_straddle_supply_swaps() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(USB_C, line_power(false)).await?;
        mock.upower_device(BATTERY, battery(2, 80.0)).await?;

        mock.change(USB_C, BATTERY_INTERFACE, online(false)).await?;
        for (incoming, outgoing) in [(USB_C, AC), (AC, USB_C)] {
            mock.upower_paths(&[incoming, outgoing, BATTERY]).await?;
            mock.upower_device(incoming, line_power(false)).await?;
            let read = mock.upower_properties(outgoing).await?;
            // The new supply comes online before the old one goes offline.
            mock.change(incoming, BATTERY_INTERFACE, online(true))
                .await?;
            mock.change(outgoing, BATTERY_INTERFACE, online(false))
                .await?;
            mock.system
                .conn
                .reply(&read.header(), &line_power(false))
                .await?;
            mock.upower_device(BATTERY, battery(2, 80.0)).await?;
        }
        let display = mock.upower_properties(DISPLAY_DEVICE).await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 15.0))
            .await?;
        mock.system
            .conn
            .reply(&display.header(), &battery(2, 15.0))
            .await?;
        mock.notification("Battery low", "Laptop battery: 15.0%", 1)
            .await?;

        // The queued swaps are replayed before one fresh aggregate read.
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await
    })
    .await
}

#[tokio::test]
async fn upower_reports_aggregate_line_power_without_relying_on_charging() -> Result<()> {
    run("power", UPOWER, async |mock| {
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(USB_C, line_power(false)).await?;
        mock.upower_device(BATTERY, battery(5, 80.0)).await?;

        // The first pass straddles the swap (USB_C read before it goes online,
        // AC read after it goes offline). Confirm before reporting disconnection.
        mock.change(AC, BATTERY_INTERFACE, online(false)).await?;
        mock.upower_paths(&[USB_C, AC, BATTERY]).await?;
        mock.upower_device(USB_C, line_power(false)).await?;
        mock.upower_device(AC, line_power(false)).await?;
        mock.upower_device(BATTERY, battery(5, 80.0)).await?;
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(false)).await?;
        mock.upower_device(USB_C, line_power(true)).await?;

        // Neither the root's battery mode nor charging progress defines line power.
        mock.change(
            UPOWER_PATH,
            UPOWER,
            Properties::from([("OnBattery".into(), true.into())]),
        )
        .await?;
        mock.properties_changed(USB_C, BATTERY_INTERFACE, Properties::new(), &["Online"])
            .await?;
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(false)).await?;
        let read = mock.upower_properties(USB_C).await?;
        mock.system
            .conn
            .reply_error(&read.header(), "org.freedesktop.DBus.Error.NoReply", &())
            .await?;
        mock.upower_device(BATTERY, battery(5, 80.0)).await?;

        // A battery notice fences unwanted notifications from startup, swapping,
        // and the failed read, and shows that battery monitoring still works.
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 15.0))
            .await?;
        mock.notification("Battery low", "Laptop battery: 15.0%", 1)
            .await?;

        mock.change(USB_C, BATTERY_INTERFACE, online(false)).await?;
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(false)).await?;
        mock.upower_device(USB_C, line_power(false)).await?;
        mock.upower_device(BATTERY, battery(2, 15.0)).await?;
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(false)).await?;
        mock.upower_device(USB_C, line_power(false)).await?;
        mock.upower_device(BATTERY, battery(2, 15.0)).await?;
        let display = mock.upower_properties(DISPLAY_DEVICE).await?;
        // A battery update queued during the power check must still be delivered.
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 5.0))
            .await?;
        mock.system
            .conn
            .reply(&display.header(), &battery(2, 14.5))
            .await?;
        mock.notification("External power disconnected", "Battery: 14.5%", 1)
            .await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await?;

        mock.change(USB_C, BATTERY_INTERFACE, online(false)).await?;
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(false)).await?;
        mock.upower_device(USB_C, line_power(false)).await?;
        mock.upower_device(BATTERY, battery(2, 15.0)).await?;

        // A stale signal payload must not override a fresh property read.
        mock.change(AC, BATTERY_INTERFACE, online(false)).await?;
        mock.upower_paths(&[AC, USB_C, BATTERY]).await?;
        mock.upower_device(AC, line_power(true)).await?;
        mock.upower_device(DISPLAY_DEVICE, battery(5, 14.0)).await?;
        mock.notification("External power connected", "Battery: 14.0%", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn upower_rebaselines_external_power_after_restart_without_a_battery() -> Result<()> {
    upower_owner_change(false).await
}

#[tokio::test]
async fn upower_rebaselines_even_if_the_same_peer_reacquires_the_name() -> Result<()> {
    upower_owner_change(true).await
}

async fn upower_owner_change(reuse_peer: bool) -> Result<()> {
    run("power", UPOWER, async move |mock| {
        mock.upower_paths(&[AC]).await?;
        mock.upower_device(AC, line_power(true)).await?;

        // The retiring owner can still answer unique-name calls. Complete a
        // candidate edge's display read only after the well-known name moves.
        mock.change(AC, BATTERY_INTERFACE, online(false)).await?;
        for _ in 0..2 {
            mock.upower_paths(&[AC]).await?;
            mock.upower_device(AC, line_power(false)).await?;
        }
        let display = mock.upower_properties(DISPLAY_DEVICE).await?;
        let replacement = if reuse_peer {
            None
        } else {
            Some(Peer::connect(&mock.system_address).await?)
        };
        mock.system.conn.release_name(UPOWER).await?;
        replacement
            .as_ref()
            .unwrap_or(&mock.system)
            .conn
            .request_name(UPOWER)
            .await?;
        mock.system
            .conn
            .reply(&display.header(), &Properties::new())
            .await?;
        if let Some(replacement) = replacement {
            mock.system = replacement;
        }
        // A single online device establishes the new baseline. Unlike an
        // offline snapshot, it does not need a quiet window across devices.
        mock.upower_paths(&[USB_C]).await?;
        mock.upower_device(USB_C, line_power(true)).await?;

        mock.upower_topology_changed("DeviceRemoved", USB_C).await?;
        mock.upower_paths(&[]).await?;
        mock.upower_paths(&[]).await?;
        mock.upower_device(DISPLAY_DEVICE, Properties::new())
            .await?;
        mock.notification("External power disconnected", "", 1)
            .await?;

        mock.upower_topology_changed("DeviceAdded", USB_C).await?;
        mock.upower_device(USB_C, line_power(true)).await?;
        mock.upower_paths(&[USB_C]).await?;
        mock.upower_device(USB_C, line_power(true)).await?;
        let display = mock.upower_properties(DISPLAY_DEVICE).await?;
        mock.system
            .conn
            .reply_error(
                &display.header(),
                "org.freedesktop.DBus.Error.UnknownObject",
                &(),
            )
            .await?;
        mock.notification("External power connected", "", 1).await
    })
    .await
}

#[tokio::test]
async fn network_discards_addresses_read_across_a_detached_config() -> Result<()> {
    detach_during_read(false).await
}

#[tokio::test]
async fn network_does_not_seed_addresses_from_a_detached_config() -> Result<()> {
    detach_during_read(true).await
}

async fn detach_during_read(startup: bool) -> Result<()> {
    const DEVICE_PATH: &str = "/org/freedesktop/NetworkManager/Devices/1";
    const DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
    const IP_PATH: &str = "/org/freedesktop/NetworkManager/IP4Config/1";
    run("network", NM, async move |mock| {
        let call = mock.system.call(NM_PATH, PROPERTIES, "Get").await?;
        reply_connectivity(mock, &call, 1).await?;
        let call = mock.system.call(NM_PATH, NM, "GetDevices").await?;
        mock.system
            .conn
            .reply(
                &call.header(),
                &vec![OwnedObjectPath::try_from(DEVICE_PATH)?],
            )
            .await?;
        let call = mock.system.call(DEVICE_PATH, PROPERTIES, "GetAll").await?;
        let reference = |path| -> Result<_> {
            Ok((
                "Ip4Config".into(),
                OwnedValue::try_from(Value::from(OwnedObjectPath::try_from(path)?))?,
            ))
        };
        let properties = Properties::from([
            ("Interface".into(), Str::from("test0").into()),
            reference(if startup { IP_PATH } else { "/" })?,
        ]);
        mock.system.conn.reply(&call.header(), &properties).await?;
        if !startup {
            mock.change(
                DEVICE_PATH,
                DEVICE_IFACE,
                Properties::from([reference(IP_PATH)?]),
            )
            .await?;
        }
        let call = mock.system.call(IP_PATH, PROPERTIES, "Get").await?;
        mock.change(
            DEVICE_PATH,
            DEVICE_IFACE,
            Properties::from([reference("/")?]),
        )
        .await?;
        let addresses = Value::from(vec![Properties::from([
            ("address".into(), Str::from("192.0.2.10").into()),
            ("prefix".into(), 24_u32.into()),
        ])]);
        mock.system.conn.reply(&call.header(), &addresses).await?;
        mock.change(
            NM_PATH,
            NM,
            Properties::from([("Connectivity".into(), 2_u32.into())]),
        )
        .await?;
        mock.notification("Network connectivity", "Captive portal detected", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn network_manager_connectivity_reaches_desktop() -> Result<()> {
    run("network", NM, async |mock| {
        let baseline = mock.system.call(NM_PATH, PROPERTIES, "Get").await?;
        reply_connectivity(mock, &baseline, 1).await?;
        let devices = mock.system.call(NM_PATH, NM, "GetDevices").await?;
        mock.system
            .conn
            .reply(&devices.header(), &Vec::<OwnedObjectPath>::new())
            .await?;
        mock.change(
            NM_PATH,
            NM,
            HashMap::from([("Connectivity".into(), 2_u32.into())]),
        )
        .await?;
        mock.notification("Network connectivity", "Captive portal detected", 1)
            .await
    })
    .await
}

#[tokio::test]
async fn network_events_are_filtered_independently_for_desktop_and_script() -> Result<()> {
    const DEVICE_PATH: &str = "/org/freedesktop/NetworkManager/Devices/1";
    const DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
    const IP_PATH: &str = "/org/freedesktop/NetworkManager/IP4Config/1";
    const IP_IFACE: &str = "org.freedesktop.NetworkManager.IP4Config";

    let dir = tempfile::tempdir()?;
    let hook = dir.path().join("record events");
    symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/append-hook-arguments.sh"),
        &hook,
    )?;
    let script = toml::Value::String(hook.to_str().context("non-UTF-8 test path")?.to_owned());
    let delivery = format!(
        "desktop = true\nscript = {script}\ntimeout_seconds = 5\n\
         desktop_exclude = ['network.ip.assigned', 'network.ip.lost']\n\
         script_exclude = ['network.connectivity', 'network.ip.lost']\n"
    );
    let acknowledgement = dir.path().join("record events.out");
    let expected = concat!(
        "network.ip.assigned\0IP address assigned\0test0 IPv4: 192.0.2.10/24\0normal\0",
        "network.device.failed\0Network connection failed\0test0 (NetworkManager reason 5)\0critical\0",
    ).as_bytes();

    run_with_delivery("network", NM, &delivery, async |mock| {
        let baseline = mock.system.call(NM_PATH, PROPERTIES, "Get").await?;
        reply_connectivity(mock, &baseline, 1).await?;
        let devices = mock.system.call(NM_PATH, NM, "GetDevices").await?;
        mock.system
            .conn
            .reply(
                &devices.header(),
                &vec![OwnedObjectPath::try_from(DEVICE_PATH)?],
            )
            .await?;
        let device = mock.system.call(DEVICE_PATH, PROPERTIES, "GetAll").await?;
        ensure!(device.body().deserialize::<&str>()? == DEVICE_IFACE);
        let ip_reference = |path| -> Result<_> {
            let value = OwnedValue::try_from(Value::from(OwnedObjectPath::try_from(path)?))?;
            Ok(("Ip4Config".into(), value))
        };
        let baseline = Properties::from([
            ("Interface".into(), OwnedValue::from(Str::from("test0"))),
            ip_reference("/")?,
        ]);
        mock.system.conn.reply(&device.header(), &baseline).await?;

        // Assignment is script-only; loss is filtered for both outputs.
        mock.change(
            DEVICE_PATH,
            DEVICE_IFACE,
            Properties::from([ip_reference(IP_PATH)?]),
        )
        .await?;
        let ip = mock.system.call(IP_PATH, PROPERTIES, "Get").await?;
        ensure!(ip.body().deserialize::<(&str, &str)>()? == (IP_IFACE, "AddressData"));
        let addresses = Value::from(vec![Properties::from([
            ("address".into(), OwnedValue::from(Str::from("192.0.2.10"))),
            ("prefix".into(), 24_u32.into()),
        ])]);
        mock.system.conn.reply(&ip.header(), &addresses).await?;
        // Detach only after the address assignment has been confirmed and delivered.
        wait_for_file(&acknowledgement, |data| data.ends_with(b"normal\0")).await?;
        mock.change(
            DEVICE_PATH,
            DEVICE_IFACE,
            Properties::from([ip_reference("/")?]),
        )
        .await?;

        // Connectivity is desktop-only; failure is delivered to both and marks the end.
        mock.change(
            NM_PATH,
            NM,
            Properties::from([("Connectivity".into(), 2_u32.into())]),
        )
        .await?;
        mock.system
            .conn
            .emit_signal(
                None::<&str>,
                DEVICE_PATH,
                DEVICE_IFACE,
                "StateChanged",
                &(120_u32, 70_u32, 5_u32),
            )
            .await?;
        mock.notification("Network connectivity", "Captive portal detected", 1)
            .await?;
        mock.notification(
            "Network connection failed",
            "test0 (NetworkManager reason 5)",
            2,
        )
        .await?;
        wait_for_file(&acknowledgement, |data| data.len() >= expected.len()).await?;
        Ok(())
    })
    .await?;

    assert_eq!(fs::read(acknowledgement)?, expected);
    Ok(())
}

#[tokio::test]
async fn successful_desktop_delivery_does_not_clear_a_skipped_hook_error() -> Result<()> {
    const DEVICE_PATH: &str = "/org/freedesktop/NetworkManager/Devices/1";
    const DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";

    let dir = tempfile::tempdir()?;
    let script = write_delivery_hook(
        dir.path(),
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$0.out\"\nexit 1\n",
    )?;
    let acknowledgement = dir.path().join("delivery-hook.out");
    let delivery = format!(
        "desktop = true\nscript = {script}\ntimeout_seconds = 5\n\
         desktop_exclude = ['network.device.activated']\n\
         script_exclude = ['network.connectivity']\n"
    );
    let log = run_with_delivery("network", NM, &delivery, async |mock| {
        let baseline = mock.system.call(NM_PATH, PROPERTIES, "Get").await?;
        reply_connectivity(mock, &baseline, 1).await?;
        let devices = mock.system.call(NM_PATH, NM, "GetDevices").await?;
        mock.system
            .conn
            .reply(
                &devices.header(),
                &vec![OwnedObjectPath::try_from(DEVICE_PATH)?],
            )
            .await?;
        let device = mock.system.call(DEVICE_PATH, PROPERTIES, "GetAll").await?;
        ensure!(device.body().deserialize::<&str>()? == DEVICE_IFACE);
        let baseline =
            Properties::from([("Interface".into(), OwnedValue::from(Str::from("test0")))]);
        mock.system.conn.reply(&device.header(), &baseline).await?;

        for attempt in 1..=3 {
            mock.system
                .conn
                .emit_signal(
                    None::<&str>,
                    DEVICE_PATH,
                    DEVICE_IFACE,
                    "StateChanged",
                    &(100_u32, 30_u32, 0_u32),
                )
                .await?;
            wait_for_file(&acknowledgement, |data| {
                data.iter().filter(|&&byte| byte == b'\n').count() >= attempt
            })
            .await?;
            if attempt == 2 {
                // The second hook started after the first error was reported.
                mock.change(
                    NM_PATH,
                    NM,
                    Properties::from([("Connectivity".into(), 2_u32.into())]),
                )
                .await?;
                mock.notification("Network connectivity", "Captive portal detected", 1)
                    .await?;
            }
            mock.system
                .conn
                .emit_signal(
                    None::<&str>,
                    DEVICE_PATH,
                    DEVICE_IFACE,
                    "StateChanged",
                    &(30_u32, 100_u32, 0_u32),
                )
                .await?;
        }
        Ok(())
    })
    .await?;
    assert_eq!(
        log.matches("delivery failed: script hook:").count(),
        1,
        "{log}"
    );
    Ok(())
}

async fn reply_connectivity(mock: &Mock, call: &Message, value: u32) -> Result<()> {
    ensure!(
        call.body().deserialize::<(&str, &str)>()? == (NM, "Connectivity"),
        "Get requested the wrong NetworkManager property"
    );
    mock.system
        .conn
        .reply(&call.header(), &Value::U32(value))
        .await?;
    Ok(())
}

async fn wait_for_file(path: &Path, ready: impl Fn(&[u8]) -> bool) -> Result<Vec<u8>> {
    timeout(WAIT, async {
        loop {
            match fs::read(path) {
                Ok(data) if ready(&data) => return Ok(data),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("read hook acknowledgement"),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .with_context(|| format!("waiting for hook acknowledgement at {}", path.display()))?
}

fn write_delivery_hook(dir: &Path, contents: &str) -> Result<toml::Value> {
    use std::os::unix::fs::PermissionsExt;

    let hook = dir.join("delivery-hook");
    fs::write(&hook, contents)?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
    Ok(toml::Value::String(
        hook.to_str().context("non-UTF-8 test path")?.to_owned(),
    ))
}

async fn begin_battery_discharge(mock: &mut Mock) -> Result<()> {
    for _ in 0..2 {
        mock.upower_paths(&[BATTERY]).await?;
        mock.upower_device(BATTERY, battery(2, 50.0)).await?;
    }
    mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 15.0))
        .await
}

#[tokio::test]
async fn desktop_critical_does_not_wait_for_a_script_only_low_event() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = write_delivery_hook(
        dir.path(),
        "#!/bin/sh\nprintf '%s' \"$1\" > \"$0.out\"\nexec sleep 4\n",
    )?;
    let delivery = format!(
        "desktop = true\nscript = {script}\ntimeout_seconds = 1\n\
         desktop_exclude = ['battery.low']\nscript_exclude = ['battery.critical']\n"
    );
    let log = run_with_delivery("power", UPOWER, &delivery, async |mock| {
        begin_battery_discharge(mock).await?;
        wait_for_file(&dir.path().join("delivery-hook.out"), |data| {
            data == b"battery.low"
        })
        .await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 5.0))
            .await?;
        let prompt = timeout(
            Duration::from_millis(500),
            mock.notification("Battery critical", "Laptop battery: 5.0%", 2),
        )
        .await;
        // If this regresses, let the daemon clean up the already-started hook.
        if prompt.is_err() {
            mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
                .await?;
        }
        prompt.context("desktop critical waited for the script-only low event")?
    })
    .await?;
    ensure!(log.contains("timed out after 1 seconds"), "{log}");
    Ok(())
}

#[tokio::test]
async fn script_critical_does_not_wait_for_a_desktop_only_low_event() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = write_delivery_hook(
        dir.path(),
        "#!/bin/sh\nprintf '%s %s' \"$1\" \"$4\" > \"$0.out\"\n",
    )?;
    let delivery = format!(
        "desktop = true\nscript = {script}\ntimeout_seconds = 5\n\
         desktop_exclude = ['battery.critical']\nscript_exclude = ['battery.low']\n"
    );
    run_with_delivery("power", UPOWER, &delivery, async |mock| {
        begin_battery_discharge(mock).await?;
        let held = mock
            .desktop
            .call(NOTIFICATION_PATH, NOTIFICATIONS, "Notify")
            .await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 5.0))
            .await?;
        let acknowledgement = dir.path().join("delivery-hook.out");
        timeout(
            Duration::from_secs(2),
            wait_for_file(&acknowledgement, |data| {
                data == b"battery.critical critical"
            }),
        )
        .await
        .context("script critical waited for the held desktop-only Notify")??;
        mock.desktop.conn.reply(&held.header(), &1_u32).await?;
        Ok(())
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn desktop_errors_do_not_expose_notification_daemon_text() -> Result<()> {
    const MARKER: &str = "PRIVATE-Notify-details-xyz";
    let log = run_with_delivery(
        "power",
        UPOWER,
        "desktop = true\nscript = ''\ntimeout_seconds = 5\ndesktop_exclude = []\nscript_exclude = []\n",
        async |mock| {
            begin_battery_discharge(mock).await?;
            let failed = mock.desktop.call(NOTIFICATION_PATH, NOTIFICATIONS, "Notify").await?;
            mock.desktop.conn.reply_error(&failed.header(), "org.freedesktop.DBus.Error.Failed", &MARKER).await?;
            mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 5.0)).await?;
            mock.notification("Battery critical", "Laptop battery: 5.0%", 2).await
        },
    ).await?;
    ensure!(log.contains("desktop notification"), "{log}");
    ensure!(!log.contains(MARKER), "Notify leaked its error body: {log}");
    Ok(())
}

#[tokio::test]
async fn shutdown_finishes_both_active_outputs_without_starting_queued_hooks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = write_delivery_hook(
        dir.path(),
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$0.out\"\nif [ \"$1\" = battery.low ]; then\n    printf '%s\\n' \"$$\" > \"$0.pid\"\n    exec sleep 4\nfi\n",
    )?;
    let delivery = format!(
        "desktop = true\nscript = {script}\ntimeout_seconds = 2\n\
         desktop_exclude = []\nscript_exclude = ['battery.full']\n"
    );
    let pid_path = dir.path().join("delivery-hook.pid");
    let mut pid = None;
    let log = run_with_delivery("power", UPOWER, &delivery, async |mock| {
        begin_battery_discharge(mock).await?;
        mock.notification("Battery low", "Laptop battery: 15.0%", 1)
            .await?;
        let data = wait_for_file(&pid_path, |data| data.ends_with(b"\n")).await?;
        pid = Some(std::str::from_utf8(&data)?.trim().parse::<u32>()?);
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 5.0))
            .await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(4, 100.0))
            .await?;
        // The router cannot reach this desktop-only event until critical is
        // enqueued for the hook. Leave Notify unanswered through SIGTERM.
        let held = mock
            .desktop
            .call(NOTIFICATION_PATH, NOTIFICATIONS, "Notify")
            .await
            .context("wait for the desktop barrier after the critical hook was queued")?;
        type Notify<'a> = (
            &'a str,
            u32,
            &'a str,
            &'a str,
            &'a str,
            Vec<&'a str>,
            HashMap<&'a str, Value<'a>>,
            i32,
        );
        let body = held.body();
        let (_, _, _, title, _, _, _, _): Notify<'_> = body.deserialize()?;
        ensure!(
            title == "Battery full",
            "expected the desktop barrier, got {title:?}"
        );
        Ok(())
    })
    .await?;
    ensure!(
        log.contains("desktop notification: timed out after 2 seconds"),
        "{log}"
    );
    ensure!(
        log.lines().any(
            |line| line.starts_with("syschime: delivery failed: script hook:")
                && line.ends_with(": timed out after 2 seconds")
        ),
        "{log}"
    );
    ensure!(fs::read(dir.path().join("delivery-hook.out"))? == b"battery.low\n");
    let pid = pid.context("hook did not acknowledge start")?;
    ensure!(
        !Path::new(&format!("/proc/{pid}/stat")).try_exists()?,
        "hook leader {pid} was not reaped"
    );
    Ok(())
}

#[tokio::test]
async fn hooks_remain_sequential_while_desktop_advances() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = write_delivery_hook(
        dir.path(),
        "#!/bin/sh\n\
         printf 'start %s\\n' \"$1\" >> \"$0.out\"\n\
         if [ \"$1\" = battery.low ]; then\n\
             i=0\n\
             while [ ! -e \"$0.release\" ] && [ \"$i\" -lt 200 ]; do\n\
                 sleep 0.02\n\
                 i=$((i + 1))\n\
             done\n\
             [ -e \"$0.release\" ] || exit 23\n\
         fi\n\
         printf 'finish %s\\n' \"$1\" >> \"$0.out\"\n",
    )?;
    let delivery = format!(
        "desktop = true\nscript = {script}\ntimeout_seconds = 5\n\
         desktop_exclude = []\nscript_exclude = []\n"
    );
    let log_file = dir.path().join("delivery-hook.out");
    let expected =
        b"start battery.low\nfinish battery.low\nstart battery.critical\nfinish battery.critical\n";
    run_with_delivery("power", UPOWER, &delivery, async |mock| {
        begin_battery_discharge(mock).await?;
        mock.notification("Battery low", "Laptop battery: 15.0%", 1)
            .await?;
        wait_for_file(&log_file, |data| data.ends_with(b"\n")).await?;
        mock.change(BATTERY, BATTERY_INTERFACE, battery(2, 5.0))
            .await?;
        mock.notification("Battery critical", "Laptop battery: 5.0%", 2)
            .await?;
        fs::write(dir.path().join("delivery-hook.release"), b"")?;
        let actual = wait_for_file(&log_file, |data| data.len() >= expected.len()).await?;
        assert_eq!(
            String::from_utf8_lossy(&actual),
            String::from_utf8_lossy(expected)
        );
        Ok(())
    })
    .await?;
    Ok(())
}
