// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::{collections::HashMap, fs, path::Path, process::Stdio, time::Duration};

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

    async fn replace_bluez(&mut self) -> Result<()> {
        let replacement = Peer::connect(&self.system_address).await?;
        let bus = DBusProxy::new(&replacement.conn).await?;
        let mut lost = bus
            .receive_name_owner_changed_with_args(&[(0, BLUEZ), (2, "")])
            .await?;
        // Disconnect without replying to GetManagedObjects. Wait for the bus to
        // retire the old owner before the replacement claims the name.
        self.system.conn.clone().close().await?;
        timeout(WAIT, lost.next())
            .await
            .context("waiting for BlueZ owner loss")?
            .context("BlueZ owner loss stream closed")?;
        replacement.conn.request_name(BLUEZ).await?;
        self.system = replacement;
        Ok(())
    }

    async fn change(&self, path: &str, interface: &str, changed: Properties) -> Result<()> {
        self.system
            .conn
            .emit_signal(
                None::<&str>,
                path,
                PROPERTIES,
                "PropertiesChanged",
                &(interface, changed, Vec::<&str>::new()),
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
            exercise(dir.path(), &session_address, source, &mut mock, scenario).await
        })
        .await
        .context("private session bus")
    })
    .await
    .context("private system bus")
}

async fn with_bus(config: &Path, run: impl AsyncFnOnce(String) -> Result<()>) -> Result<()> {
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

fn finish(result: Result<()>, cleanup: Result<()>) -> Result<()> {
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("cleanup also failed: {cleanup:#}")))
        }
        (result, cleanup) => result.and(cleanup),
    }
}

async fn exercise(
    dir: &Path,
    session_address: &str,
    source: &str,
    mock: &mut Mock,
    scenario: impl AsyncFnOnce(&mut Mock) -> Result<()>,
) -> Result<()> {
    let config = dir.join("config.toml");
    fs::write(
        &config,
        format!(
            "[sources]\nhardware = false\nbluetooth = {}\npower = {}\nnetwork = {}\n\
             [battery]\ncritical = 5\nlow = 15\nfull = 100\n\
             [delivery]\ndesktop = true\nscript = ''\ntimeout_seconds = 5\n",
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
            fs::read_to_string(log).unwrap_or_else(|error| error.to_string())
        )
    })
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
        mock.replace_bluez().await?;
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
async fn upower_battery_thresholds_use_normal_and_critical_urgency() -> Result<()> {
    run("power", UPOWER, async |mock| {
        let enumerate = mock
            .system
            .call(UPOWER_PATH, UPOWER, "EnumerateDevices")
            .await?;
        mock.system
            .conn
            .reply(
                &enumerate.header(),
                &vec![OwnedObjectPath::try_from(BATTERY)?],
            )
            .await?;
        let baseline = mock.system.call(BATTERY, PROPERTIES, "GetAll").await?;
        ensure!(
            baseline.body().deserialize::<&str>()? == BATTERY_INTERFACE,
            "GetAll requested the wrong battery interface"
        );
        let properties = Properties::from([
            ("Type".into(), 2_u32.into()),  // Battery
            ("State".into(), 2_u32.into()), // Discharging
            ("IsPresent".into(), true.into()),
            ("Percentage".into(), 50_f64.into()),
            ("Model".into(), Str::from("Laptop battery").into()),
        ]);
        mock.system
            .conn
            .reply(&baseline.header(), &properties)
            .await?;
        // Test the configured boundaries, which must be inclusive.
        for (percentage, title, body, urgency) in [
            (15.0, "Battery low", "Laptop battery: 15.0%", 1),
            (5.0, "Battery critical", "Laptop battery: 5.0%", 2),
        ] {
            mock.change(
                BATTERY,
                BATTERY_INTERFACE,
                HashMap::from([("Percentage".into(), OwnedValue::from(percentage))]),
            )
            .await?;
            mock.notification(title, body, urgency).await?;
        }
        Ok(())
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
