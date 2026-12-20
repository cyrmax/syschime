// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use zbus::{
    Message,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue},
};

use crate::{
    bus::{Service, Update, transient, verify_sender},
    config::Battery,
    event::{Event, Tx},
};

const UPOWER: &str = "org.freedesktop.UPower";
const ROOT: &str = "/org/freedesktop/UPower";
const DBUS: &str = "org.freedesktop.DBus";
const DISPLAY_DEVICE: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const DEVICE: &str = "org.freedesktop.UPower.Device";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const KEYS: &[&str] = &[
    "Type",
    "IsPresent",
    "Percentage",
    "BatteryLevel",
    "WarningLevel",
    "State",
    "Model",
    "Serial",
];
const HYSTERESIS: f64 = 2.0;

type Properties = HashMap<String, OwnedValue>;

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Danger {
    #[default]
    Normal,
    Low,
    Critical,
    Empty,
}

#[derive(Default)]
struct Latch {
    seen: bool,
    danger: Danger,
    full: bool,
}

struct Reading {
    percent: Option<f64>,
    danger: Option<Danger>,
    full: Option<bool>,
}

impl Reading {
    fn from_properties(properties: &Properties, settings: Battery) -> Option<Self> {
        let kind = uint(properties, "Type")?;
        let present = bool::try_from(properties.get("IsPresent")?).ok()?;
        if !present || !matches!(kind, 2 | 5..=28) {
            return None;
        }
        let state = uint(properties, "State");
        let level = uint(properties, "BatteryLevel");
        let coarse = matches!(level, Some(3 | 4 | 6..=8));
        let percent = (!coarse)
            .then(|| f64::try_from(properties.get("Percentage")?).ok())
            .flatten()
            .filter(|value| (0.0..=100.0).contains(value))
            // Some devices with an unknown state have a default, not measured, zero.
            .filter(|value| *value > 0.0 || matches!(state, Some(1..=6)));
        let warning = match uint(properties, "WarningLevel") {
            Some(3) => Some(Danger::Low),
            Some(4 | 5) => Some(Danger::Critical),
            Some(1 | 2) => Some(Danger::Normal),
            _ => None,
        };
        let measured = match level {
            Some(3) => Some(Danger::Low),
            Some(4) => Some(Danger::Critical),
            Some(6..=8) => Some(Danger::Normal),
            _ => percent.map(|value| match value {
                0.0 => Danger::Empty,
                _ if value <= f64::from(settings.critical) => Danger::Critical,
                _ if value <= f64::from(settings.low) => Danger::Low,
                _ => Danger::Normal,
            }),
        };
        let danger = if state == Some(3) {
            Some(Danger::Empty)
        } else {
            measured
                .max(warning)
                .or((state == Some(4)).then_some(Danger::Normal))
        };
        let full = match (danger, level, state, percent) {
            (Some(Danger::Low | Danger::Critical | Danger::Empty), _, _, _) => Some(false),
            (_, Some(8), _, _) | (_, _, Some(4), _) => Some(true),
            (_, Some(3 | 4 | 6 | 7), _, _) => Some(false),
            (_, _, _, Some(value)) => Some(value >= f64::from(settings.full)),
            _ => None,
        };
        Some(Self {
            percent,
            danger,
            full,
        })
    }
}

impl Latch {
    fn update(&mut self, reading: &Reading, settings: Battery, baseline: bool) -> Option<Notice> {
        let first = !self.seen;
        self.seen |= reading.danger.is_some() || reading.full.is_some();
        let danger_notice = reading.danger.and_then(|danger| {
            let rearm = match self.danger {
                Danger::Empty => HYSTERESIS,
                Danger::Critical => f64::from(settings.critical) + HYSTERESIS,
                Danger::Low => f64::from(settings.low) + HYSTERESIS,
                Danger::Normal => 0.0,
            };
            if danger < self.danger
                && reading
                    .percent
                    .is_some_and(|value| value < rearm.min(100.0))
            {
                return None;
            }
            let worsened = danger > self.danger;
            self.danger = danger;
            match (worsened, danger) {
                (true, Danger::Empty) => Some(Notice::Empty),
                (true, Danger::Critical) => Some(Notice::Critical),
                (true, Danger::Low) if !first || !baseline => Some(Notice::Low),
                _ => None,
            }
        });
        let mut full_notice = None;
        if reading.full == Some(true) {
            if !self.full && (!first || !baseline) {
                full_notice = Some(Notice::Full);
            }
            self.full = true;
        } else if reading.full == Some(false)
            && reading
                .percent
                .is_none_or(|value| value <= (f64::from(settings.full) - HYSTERESIS).max(0.0))
        {
            self.full = false;
        }
        danger_notice.or(full_notice)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Notice {
    Empty,
    Critical,
    Low,
    Full,
}

impl Notice {
    fn event(self, label: &str, percent: Option<f64>) -> Event {
        let (kind, title) = match self {
            Self::Empty => ("battery.empty", "Battery empty"),
            Self::Critical => ("battery.critical", "Battery critical"),
            Self::Low => ("battery.low", "Battery low"),
            Self::Full => ("battery.full", "Battery full"),
        };
        let body =
            percent.map_or_else(|| label.to_owned(), |value| format!("{label}: {value:.1}%"));
        let event = Event::new(kind, title, body);
        if matches!(self, Self::Empty | Self::Critical) {
            event.critical()
        } else {
            event
        }
    }
}

#[derive(Default)]
struct Entry {
    properties: Properties,
    latch: Latch,
}

impl Entry {
    fn replace(&mut self, properties: Properties) {
        if let (Some(before), Some(after)) = (
            text(&self.properties, "Serial"),
            text(&properties, "Serial"),
        ) && before != after
        {
            self.latch = Latch::default();
        }
        self.properties = properties;
    }

    fn evaluate(&mut self, path: &str, settings: Battery, baseline: bool) -> Option<Event> {
        if self
            .properties
            .get("IsPresent")
            .and_then(|value| bool::try_from(value).ok())
            == Some(false)
        {
            self.latch = Latch::default();
        }
        let reading = Reading::from_properties(&self.properties, settings)?;
        let label = text(&self.properties, "Model")
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
        self.latch
            .update(&reading, settings, baseline)
            .map(|notice| notice.event(label, reading.percent))
    }
}

fn uint(properties: &Properties, key: &str) -> Option<u32> {
    u32::try_from(properties.get(key)?).ok()
}

fn text<'a>(properties: &'a Properties, key: &str) -> Option<&'a str> {
    let value = <&str>::try_from(properties.get(key)?).ok()?;
    (!value.trim().is_empty()).then_some(value)
}

#[derive(Default)]
struct Monitor {
    devices: HashMap<OwnedObjectPath, Entry>,
    needs_baseline: bool,
}

impl Monitor {
    async fn baseline(&mut self, service: &Service, settings: Battery) -> Result<Vec<Event>> {
        let reply = match service
            .connection()
            .call_method(
                Some(service.owner()),
                ROOT,
                Some(UPOWER),
                "EnumerateDevices",
                &(),
            )
            .await
        {
            Ok(reply) => {
                verify_sender(&reply, service.owner())?;
                reply
            }
            Err(error) if transient(&error) => {
                self.needs_baseline = true;
                return Ok(Vec::new());
            }
            Err(error) => return Err(rpc_error("enumerating UPower devices", error)),
        };
        let paths: Vec<OwnedObjectPath> = reply
            .body()
            .deserialize()
            .map_err(|_| anyhow!("invalid UPower EnumerateDevices reply"))?;
        // A failed read partway through enumeration must not commit a partial baseline.
        let mut snapshot = Vec::new();
        for path in paths
            .into_iter()
            .filter(|path| path.as_str() != DISPLAY_DEVICE)
        {
            match get_all(service, path.as_str()).await? {
                Lookup::Found(properties) => snapshot.push((path, properties)),
                Lookup::Missing => {}
                Lookup::Unavailable => {
                    self.needs_baseline = true;
                    return Ok(Vec::new());
                }
            }
        }
        Ok(self.install_baseline(snapshot, settings))
    }

    fn install_baseline(
        &mut self,
        snapshot: Vec<(OwnedObjectPath, Properties)>,
        settings: Battery,
    ) -> Vec<Event> {
        let mut previous = std::mem::take(&mut self.devices);
        let mut events = Vec::new();
        for (path, properties) in snapshot {
            let mut entry = previous.remove(&path).unwrap_or_default();
            entry.replace(properties);
            events.extend(entry.evaluate(path.as_str(), settings, true));
            self.devices.insert(path, entry);
        }
        self.needs_baseline = false;
        events
    }

    async fn refresh(
        &mut self,
        service: &Service,
        path: &ObjectPath<'_>,
        settings: Battery,
    ) -> Result<Vec<Event>> {
        match get_all(service, path.as_str()).await? {
            Lookup::Found(properties) => {
                let entry = self.devices.entry(path.to_owned().into()).or_default();
                entry.replace(properties);
                Ok(entry
                    .evaluate(path.as_str(), settings, false)
                    .into_iter()
                    .collect())
            }
            Lookup::Missing => Ok(Vec::new()),
            Lookup::Unavailable => {
                self.needs_baseline = true;
                Ok(Vec::new())
            }
        }
    }

    async fn signal(
        &mut self,
        service: &Service,
        message: Message,
        settings: Battery,
    ) -> Result<Vec<Event>> {
        let header = message.header();
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());
        let Some(path) = header.path() else {
            return Ok(Vec::new());
        };
        match (interface, member) {
            (Some(UPOWER), Some("DeviceAdded" | "DeviceRemoved")) if path.as_str() == ROOT => {
                let device: OwnedObjectPath = message.body().deserialize()?;
                if device.as_str() == DISPLAY_DEVICE {
                    return Ok(Vec::new());
                }
                if self.needs_baseline {
                    return self.baseline(service, settings).await;
                }
                if member == Some("DeviceRemoved") {
                    self.devices.remove(&device);
                    Ok(Vec::new())
                } else {
                    self.refresh(service, &device, settings).await
                }
            }
            (Some(PROPERTIES), Some("PropertiesChanged")) if path.as_str() != DISPLAY_DEVICE => {
                let (interface, mut changed, invalidated): (String, Properties, Vec<String>) =
                    message.body().deserialize()?;
                if interface != DEVICE {
                    return Ok(Vec::new());
                }
                changed.retain(|key, _| KEYS.contains(&key.as_str()));
                let invalidated = invalidated.iter().any(|key| KEYS.contains(&key.as_str()));
                if changed.is_empty() && !invalidated {
                    return Ok(Vec::new());
                }
                if self.needs_baseline {
                    return self.baseline(service, settings).await;
                }
                if invalidated {
                    return self.refresh(service, path, settings).await;
                }
                let Some(entry) = self.devices.get_mut(path) else {
                    return self.refresh(service, path, settings).await;
                };
                if let (Some(before), Some(after)) =
                    (text(&entry.properties, "Serial"), text(&changed, "Serial"))
                    && before != after
                {
                    entry.latch = Latch::default();
                }
                entry.properties.extend(changed);
                Ok(entry
                    .evaluate(path.as_str(), settings, false)
                    .into_iter()
                    .collect())
            }
            _ => Ok(Vec::new()),
        }
    }
}

enum Lookup {
    Found(Properties),
    Missing,
    Unavailable,
}

async fn get_all(service: &Service, path: &str) -> Result<Lookup> {
    match service
        .connection()
        .call_method(
            Some(service.owner()),
            path,
            Some(PROPERTIES),
            "GetAll",
            &(DEVICE,),
        )
        .await
    {
        Ok(reply) => {
            verify_sender(&reply, service.owner())?;
            let mut properties: Properties = reply
                .body()
                .deserialize()
                .map_err(|_| anyhow!("invalid UPower GetAll reply"))?;
            properties.retain(|key, _| KEYS.contains(&key.as_str()));
            Ok(if properties.is_empty() {
                Lookup::Missing
            } else {
                Lookup::Found(properties)
            })
        }
        Err(error) if confirmed_missing(&error, service.owner()) => Ok(Lookup::Missing),
        Err(error) if transient(&error) => Ok(Lookup::Unavailable),
        Err(error) => Err(rpc_error("reading UPower battery properties", error)),
    }
}

fn confirmed_missing(error: &zbus::Error, owner: &str) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, reply) if matches!(name.as_str(),
        "org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownInterface")
        && verify_sender(reply, owner).is_ok())
}

fn rpc_error(operation: &str, error: zbus::Error) -> anyhow::Error {
    // Error descriptions from a service can contain raw object identifiers.
    match error {
        zbus::Error::MethodError(name, ..) => anyhow!("{operation} ({name})"),
        _ => anyhow!("{operation} failed"),
    }
}

pub async fn run(tx: Tx, settings: Battery) -> Result<()> {
    let mut service = Service::new(UPOWER).await?;
    let mut monitor = Monitor::default();
    let mut initial = true;
    loop {
        let events = match service.next().await? {
            // Preserve latches across an owner restart; the new enumeration removes absent paths.
            Update::Offline if initial => {
                // UPower may be installed but idle until a client requests it. The owner
                // update, not the activation reply, establishes our generation.
                if let Err(error) = service
                    .connection()
                    .call_method(
                        Some(DBUS),
                        "/org/freedesktop/DBus",
                        Some(DBUS),
                        "StartServiceByName",
                        &(UPOWER, 0_u32),
                    )
                    .await
                {
                    let error = rpc_error("starting UPower", error);
                    eprintln!(
                        "syschime: UPower is unavailable; check that upower.service is installed and can start: {error}"
                    );
                }
                Vec::new()
            }
            Update::Offline => Vec::new(),
            Update::Online => monitor.baseline(&service, settings).await?,
            Update::Signal(message) => monitor.signal(&service, message, settings).await?,
        };
        for event in events {
            if tx.send(event).await.is_err() {
                return Ok(());
            }
        }
        initial = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: Battery = Battery {
        low: 20,
        critical: 5,
        full: 95,
    };

    fn properties(kind: u32, state: u32, percent: f64) -> Properties {
        HashMap::from([
            ("Type".into(), kind.into()),
            ("State".into(), state.into()),
            ("IsPresent".into(), true.into()),
            ("Percentage".into(), percent.into()),
        ])
    }

    fn observe(latch: &mut Latch, percent: f64, baseline: bool) -> Option<Notice> {
        let reading = Reading::from_properties(&properties(2, 2, percent), SETTINGS).unwrap();
        latch.update(&reading, SETTINGS, baseline)
    }

    #[test]
    fn startup_warns_only_for_critical_and_empty_and_dedups_restart() {
        for (percent, expected) in [
            (0.0, Some(Notice::Empty)),
            (5.0, Some(Notice::Critical)),
            (20.0, None),
            (21.0, None),
            (100.0, None),
        ] {
            let mut latch = Latch::default();
            assert_eq!(
                observe(&mut latch, percent, true),
                expected,
                "startup at {percent}"
            );
            assert_eq!(
                observe(&mut latch, percent, true),
                None,
                "restart at {percent}"
            );
            assert_eq!(
                observe(&mut latch, percent, false),
                None,
                "repeat at {percent}"
            );
        }
        let mut latch = Latch::default();
        assert_eq!(observe(&mut latch, 20.0, false), Some(Notice::Low));
        assert!(Notice::Critical.event("Battery", Some(5.0)).urgent);
        assert!(Notice::Empty.event("Battery", None).urgent);
        assert!(!Notice::Full.event("Battery", None).urgent);
    }

    #[test]
    fn thresholds_escalate_and_require_recovery_before_rearming() {
        let mut latch = Latch::default();
        for (percent, expected) in [
            (21.0, None),
            (20.0, Some(Notice::Low)),
            (21.0, None),
            (20.0, None),
            (22.0, None),
            (20.0, Some(Notice::Low)),
            (5.0, Some(Notice::Critical)),
            (6.0, None),
            (5.0, None),
            (7.0, None),
            (5.0, Some(Notice::Critical)),
            (0.0, Some(Notice::Empty)),
            (1.0, None),
            (0.0, None),
            (2.0, None),
            (0.0, Some(Notice::Empty)),
        ] {
            assert_eq!(
                observe(&mut latch, percent, false),
                expected,
                "at {percent}"
            );
        }
    }

    #[test]
    fn full_boundary_and_hysteresis_work_with_no_charging_status_requirement() {
        let mut latch = Latch::default();
        for (percent, expected) in [
            (94.9, None),
            (95.0, Some(Notice::Full)),
            (94.0, None),
            (95.0, None),
            (93.0, None),
            (95.0, Some(Notice::Full)),
        ] {
            assert_eq!(
                observe(&mut latch, percent, false),
                expected,
                "at {percent}"
            );
        }
    }

    #[test]
    fn coarse_peripheral_readings_replace_estimates_and_state_can_confirm_empty() {
        let mut latch = Latch::default();
        let mut props = properties(17, 0, 0.0);
        let evaluate = |latch: &mut Latch, props: &Properties| {
            let reading = Reading::from_properties(props, SETTINGS).unwrap();
            latch.update(&reading, SETTINGS, false)
        };
        assert_eq!(evaluate(&mut latch, &props), None);
        props.insert("BatteryLevel".into(), 6_u32.into());
        assert_eq!(evaluate(&mut latch, &props), None);
        props.insert("BatteryLevel".into(), 3_u32.into());
        assert_eq!(evaluate(&mut latch, &props), Some(Notice::Low));
        props.insert("WarningLevel".into(), 4_u32.into());
        assert_eq!(evaluate(&mut latch, &props), Some(Notice::Critical));
        props.insert("State".into(), 3_u32.into());
        assert_eq!(evaluate(&mut latch, &props), Some(Notice::Empty));
    }

    #[test]
    fn missing_invalid_and_non_battery_readings_do_not_alert() {
        let mut latch = Latch::default();
        for percent in [f64::NAN, f64::INFINITY, -1.0, 101.0] {
            assert_eq!(observe(&mut latch, percent, false), None);
        }
        assert!(Reading::from_properties(&properties(1, 2, 0.0), SETTINGS).is_none());
        let mut props = properties(2, 2, 0.0);
        props.insert("IsPresent".into(), false.into());
        assert!(Reading::from_properties(&props, SETTINGS).is_none());
    }

    #[test]
    fn battery_replacement_rearms_depletion_at_the_same_path() {
        const PATH: &str = "/org/freedesktop/UPower/devices/battery_BAT0";
        let mut entry = Entry::default();
        for (serial, expected) in [
            ("original", Some("battery.critical")),
            ("original", None),
            ("replacement", Some("battery.critical")),
        ] {
            let mut props = properties(2, 2, 5.0);
            props.insert("Serial".into(), zbus::zvariant::Str::from(serial).into());
            entry.replace(props);
            assert_eq!(
                entry.evaluate(PATH, SETTINGS, true).map(|event| event.kind),
                expected
            );
        }
    }

    #[test]
    fn recovered_baseline_preserves_warning_latches_and_prunes_absent_devices() {
        let mut monitor = Monitor::default();
        let original = OwnedObjectPath::try_from("/devices/BAT0").unwrap();
        let removed = OwnedObjectPath::try_from("/devices/BAT1").unwrap();
        let added = OwnedObjectPath::try_from("/devices/BAT2").unwrap();
        let initial = monitor.install_baseline(
            vec![
                (original.clone(), properties(2, 2, 4.0)),
                (removed.clone(), properties(2, 2, 50.0)),
            ],
            SETTINGS,
        );
        assert_eq!(
            initial.iter().map(|event| event.kind).collect::<Vec<_>>(),
            ["battery.critical"]
        );

        monitor.needs_baseline = true;
        let recovered = monitor.install_baseline(
            vec![
                (original.clone(), properties(2, 2, 4.0)),
                (added.clone(), properties(2, 3, 0.0)),
            ],
            SETTINGS,
        );
        assert_eq!(
            recovered.iter().map(|event| event.kind).collect::<Vec<_>>(),
            ["battery.empty"]
        );
        assert!(monitor.devices.contains_key(&original));
        assert!(monitor.devices.contains_key(&added));
        assert!(!monitor.devices.contains_key(&removed));
        assert!(!monitor.needs_baseline);
    }
}
