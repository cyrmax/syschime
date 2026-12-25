// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Result, anyhow};
use zbus::{
    MatchRule, Message,
    message::Type,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue},
};

use crate::{
    bus::{Service, Update, rpc_error, transient, verify_sender},
    config::Battery,
    event::{Event, EventKind, Tx},
};

const UPOWER: &str = "org.freedesktop.UPower";
const ROOT: &str = "/org/freedesktop/UPower";
const DBUS: &str = "org.freedesktop.DBus";
const DISPLAY_DEVICE: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const DEVICE: &str = "org.freedesktop.UPower.Device";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const LINE_POWER: u32 = 1;
const ONLINE: &str = "Online";
const POWER_READ_TIMEOUT: Duration = Duration::from_secs(8);
const DISPLAY_READ_TIMEOUT: Duration = Duration::from_secs(1);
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

impl Danger {
    fn rearm_at(self, settings: Battery) -> f64 {
        match self {
            Self::Empty => HYSTERESIS,
            Self::Critical => f64::from(settings.critical) + HYSTERESIS,
            Self::Low => f64::from(settings.low) + HYSTERESIS,
            Self::Normal => 0.0,
        }
        .min(100.0)
    }
}

#[derive(Default)]
struct Latch {
    seen: bool,
    danger: Danger,
    low_latched: bool,
    early_critical: Option<EarlyCritical>,
    full: bool,
}

enum EarlyCritical {
    AwaitingPercentage,
    Minimum(f64),
}

struct Reading {
    percent: Option<f64>,
    danger: Option<Danger>,
    warning: Option<Danger>,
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
        let warning_override =
            warning.filter(|&level| percent.is_none() || level == Danger::Critical);
        let danger = if state == Some(3) {
            Some(Danger::Empty)
        } else {
            measured
                .max(warning_override)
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
            warning,
            full,
        })
    }
}

impl Latch {
    fn update(&mut self, reading: &Reading, settings: Battery, baseline: bool) -> Option<Notice> {
        let first = !self.seen;
        self.seen |= reading.danger.is_some() || reading.full.is_some();
        if let (Some(early), Some(percent)) = (&mut self.early_critical, reading.percent) {
            *early = EarlyCritical::Minimum(match *early {
                EarlyCritical::AwaitingPercentage => percent,
                EarlyCritical::Minimum(minimum) => minimum.min(percent),
            });
        }
        // A critical episode can recover before an earlier low alert rearms.
        if self.low_latched
            && match (reading.danger, reading.percent) {
                (Some(Danger::Empty), _) => false,
                (_, Some(percent)) => percent >= Danger::Low.rearm_at(settings),
                (Some(Danger::Normal), None) => true,
                _ => false,
            }
        {
            self.low_latched = false;
        }
        let danger_notice = reading.danger.and_then(|danger| {
            if danger < self.danger && !self.recovered(reading, settings) {
                return None;
            }
            let worsened = danger > self.danger;
            if danger != self.danger {
                self.early_critical = match (worsened, danger, reading.percent) {
                    (true, Danger::Critical, Some(percent))
                        if percent > f64::from(settings.critical) =>
                    {
                        Some(EarlyCritical::Minimum(percent))
                    }
                    (true, Danger::Critical, None) if reading.warning == Some(Danger::Critical) => {
                        Some(EarlyCritical::AwaitingPercentage)
                    }
                    _ => None,
                };
            }
            self.danger = danger;
            let already_low = self.low_latched;
            self.low_latched |= danger == Danger::Low;
            match (worsened, danger) {
                (true, Danger::Empty) => Some(Notice::Empty),
                (true, Danger::Critical) => Some(Notice::Critical),
                (true, Danger::Low) if !already_low && (!first || !baseline) => Some(Notice::Low),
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

    fn recovered(&self, reading: &Reading, settings: Battery) -> bool {
        let rearm = self.danger.rearm_at(settings);
        if let Some(EarlyCritical::Minimum(minimum)) = self.early_critical {
            // Connecting external power can clear a warning without restoring charge.
            return matches!(reading.warning, Some(Danger::Normal | Danger::Low))
                && reading.percent.is_some_and(|value| {
                    value > minimum && value >= rearm.max(minimum + HYSTERESIS).min(100.0)
                });
        }
        reading.percent.is_none_or(|value| value >= rearm)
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
            Self::Empty => (EventKind::BatteryEmpty, "Battery empty"),
            Self::Critical => (EventKind::BatteryCritical, "Battery critical"),
            Self::Low => (EventKind::BatteryLow, "Battery low"),
            Self::Full => (EventKind::BatteryFull, "Battery full"),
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
    percentage_pending: bool,
    recheck: bool,
}

impl Entry {
    fn replace(&mut self, properties: Properties) {
        self.percentage_pending = false;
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
        let mut reading = Reading::from_properties(&self.properties, settings)?;
        // A missing measurement after invalidation is not evidence that the
        // device switched to coarse reporting or that its charge recovered.
        if self.percentage_pending
            && !matches!(reading.danger, Some(Danger::Critical | Danger::Empty))
        {
            reading.danger = None;
            reading.full = None;
        }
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

fn device_kind(properties: &Properties) -> Option<u32> {
    uint(properties, "Type").filter(|&kind| kind != 0)
}

fn text<'a>(properties: &'a Properties, key: &str) -> Option<&'a str> {
    let value = <&str>::try_from(properties.get(key)?).ok()?;
    (!value.trim().is_empty()).then_some(value)
}

// One online supply is conclusive; all potentially relevant supplies must be
// known before we can report that no line power is available.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum LinePower {
    Offline,
    #[default]
    Unknown,
    Online,
}

impl LinePower {
    fn from_properties(properties: &Properties) -> Self {
        match device_kind(properties) {
            Some(LINE_POWER) => match properties.get(ONLINE).and_then(|v| bool::try_from(v).ok()) {
                Some(true) => Self::Online,
                Some(false) => Self::Offline,
                None => Self::Unknown,
            },
            Some(_) => Self::Offline,
            None => Self::Unknown,
        }
    }

    fn observe(&mut self, current: Self) -> bool {
        if current == Self::Unknown {
            return false;
        }
        let previous = std::mem::replace(self, current);
        previous != Self::Unknown && previous != current
    }

    fn event(self, percent: Option<f64>) -> Option<Event> {
        let (kind, title) = match self {
            Self::Online => (
                EventKind::PowerExternalConnected,
                "External power connected",
            ),
            Self::Offline => (
                EventKind::PowerExternalDisconnected,
                "External power disconnected",
            ),
            Self::Unknown => return None,
        };
        let body = percent.map_or_else(String::new, |value| format!("Battery: {value:.1}%"));
        Some(Event::new(kind, title, body))
    }
}

#[derive(Default)]
struct Monitor {
    devices: HashMap<OwnedObjectPath, Entry>,
    unknown_supplies: HashSet<OwnedObjectPath>,
    needs_baseline: bool,
    external: LinePower,
    recheck_external: bool,
    warned_external: bool,
    warned_display: bool,
}

impl Monitor {
    async fn baseline(&mut self, service: &mut Service, settings: Battery) -> Result<Vec<Event>> {
        let Some(paths) = device_paths(service).await? else {
            self.needs_baseline = true;
            return Ok(Vec::new());
        };
        // A failed read makes an offline aggregate uncertain, not the other batteries.
        let mut external = LinePower::Offline;
        let mut snapshot = Vec::new();
        let mut unknown = HashSet::new();
        for path in paths {
            match get_all(service, path.as_str()).await? {
                Lookup::Found(properties) => {
                    let reading = LinePower::from_properties(&properties);
                    if reading == LinePower::Unknown {
                        unknown.insert(path.clone());
                    }
                    external = external.max(reading);
                    snapshot.push((path, properties));
                }
                unavailable => {
                    external = external.max(LinePower::Unknown);
                    unknown.insert(path.clone());
                    if matches!(unavailable, Lookup::Unavailable) {
                        snapshot.push((path, Properties::new()));
                    }
                }
            }
        }
        if !service.owner_is_current().await? {
            self.needs_baseline = true;
            return Ok(Vec::new());
        }
        let mut current = Vec::with_capacity(snapshot.len());
        for (path, mut properties) in snapshot {
            if !replaced(service, &path)? {
                let pending = discard_overlaps(service, &path, &mut properties)?;
                current.push((path, properties, pending));
            }
        }
        self.unknown_supplies = unknown;
        let events = self.install_baseline(current, settings);
        if self.external == LinePower::Unknown {
            // A torn offline baseline would otherwise make the next online read
            // look like a connection even when one supply was online throughout.
            self.external = if external == LinePower::Offline {
                self.read_external(service, false).await
            } else {
                external
            };
            if self.external == LinePower::Offline
                && !self.validate_external(service, self.external).await
            {
                self.external = LinePower::Unknown;
            }
        }
        Ok(events)
    }

    fn install_baseline(
        &mut self,
        snapshot: Vec<(OwnedObjectPath, Properties, bool)>,
        settings: Battery,
    ) -> Vec<Event> {
        let mut previous = std::mem::take(&mut self.devices);
        let mut events = Vec::new();
        for (path, properties, percentage_pending) in snapshot {
            let mut entry = previous.remove(&path).unwrap_or_default();
            entry.recheck = false;
            if properties.is_empty() {
                // Retain identity and warning history, never stale readings.
                entry.properties.retain(|key, _| key == "Serial");
            } else {
                entry.replace(properties);
                entry.percentage_pending = percentage_pending;
            }
            events.extend(entry.evaluate(path.as_str(), settings, true));
            self.devices.insert(path, entry);
        }
        self.needs_baseline = false;
        events
    }

    async fn refresh(
        &mut self,
        service: &mut Service,
        path: &ObjectPath<'_>,
        settings: Battery,
    ) -> Result<Vec<Event>> {
        match get_all(service, path.as_str()).await? {
            Lookup::Found(mut properties) => {
                if !service.owner_is_current().await? {
                    if service.recheck_pending() {
                        self.devices
                            .entry(path.to_owned().into())
                            .or_default()
                            .recheck = true;
                    }
                    return Ok(Vec::new());
                }
                if replaced(service, path)? {
                    return Ok(Vec::new());
                }
                let pending = discard_overlaps(service, path, &mut properties)?;
                let entry = self.devices.entry(path.to_owned().into()).or_default();
                entry.replace(properties);
                entry.percentage_pending = pending;
                Ok(entry
                    .evaluate(path.as_str(), settings, false)
                    .into_iter()
                    .collect())
            }
            Lookup::Missing | Lookup::Unavailable => Ok(Vec::new()),
        }
    }

    fn device_type(&self, path: &ObjectPath<'_>) -> Option<u32> {
        self.devices
            .get(path)
            .and_then(|entry| device_kind(&entry.properties))
    }

    fn may_supply_power(&self, path: &ObjectPath<'_>) -> bool {
        self.device_type(path).is_none_or(|kind| kind == LINE_POWER)
    }

    fn line_power_properties_changed(
        &self,
        path: &ObjectPath<'_>,
        changed: &Properties,
        invalidated: &[String],
    ) -> bool {
        let may_supply = self.may_supply_power(path);
        invalidated.iter().any(|key| key == "Type")
            || (changed.contains_key("Type")
                && (may_supply || device_kind(changed).is_none_or(|kind| kind == LINE_POWER)))
            || (may_supply
                && (changed.contains_key(ONLINE) || invalidated.iter().any(|key| key == ONLINE)))
    }

    fn invalidates_offline_sample(&self, message: &Message) -> Result<bool> {
        let header = message.header();
        let Some(path) = header.path() else {
            return Ok(false);
        };
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());
        match (interface, member) {
            (Some(UPOWER), Some("DeviceAdded" | "DeviceRemoved")) if path.as_str() == ROOT => {
                Ok(message.body().deserialize::<OwnedObjectPath>()?.as_str() != DISPLAY_DEVICE)
            }
            (Some(PROPERTIES), Some("PropertiesChanged"))
                if !matches!(path.as_str(), ROOT | DISPLAY_DEVICE) =>
            {
                let (interface, changed, invalidated): (String, Properties, Vec<String>) =
                    message.body().deserialize()?;
                Ok(interface == DEVICE
                    && self.line_power_properties_changed(path, &changed, &invalidated))
            }
            _ => Ok(false),
        }
    }

    async fn validate_external(&mut self, service: &mut Service, current: LinePower) -> bool {
        let valid: Result<bool> = async {
            if !service.owner_is_current().await? {
                return Ok(false);
            }
            // Offline requires a coherent view across devices. A single online
            // supply, in contrast, is conclusive at the time it was observed.
            Ok(current != LinePower::Offline
                || !service
                    .defer_recheck_if_queued(|message| self.invalidates_offline_sample(message))?)
        }
        .await;
        self.recheck_external |= service.recheck_pending();
        match valid {
            Ok(valid) => valid,
            Err(error) => {
                warn_once(&mut self.warned_external, error);
                false
            }
        }
    }

    async fn read_external(&mut self, service: &Service, confirm_offline: bool) -> LinePower {
        let mut unknown = HashSet::new();
        let mut reading = None;
        let sample = async {
            let current = sample_external(service, &mut unknown, &mut reading).await?;
            if confirm_offline && current == LinePower::Offline {
                // Sequential reads can straddle a handover between two adapters.
                sample_external(service, &mut unknown, &mut reading).await
            } else {
                Ok(current)
            }
        };
        let result = tokio::time::timeout(POWER_READ_TIMEOUT, sample).await;
        // A timeout can cancel GetAll before it returns an error. Remember the
        // affected path, not every peripheral that sends a charge update.
        unknown.extend(reading);
        if !unknown.is_empty() || matches!(result, Ok(Ok(LinePower::Online | LinePower::Offline))) {
            self.unknown_supplies = unknown;
        }
        match result {
            Ok(Ok(current)) => current,
            Ok(Err(error)) => {
                warn_once(&mut self.warned_external, error);
                LinePower::Unknown
            }
            Err(_) => {
                warn_once(
                    &mut self.warned_external,
                    "reading UPower line power timed out",
                );
                LinePower::Unknown
            }
        }
    }

    async fn external_change(&mut self, service: &mut Service, settings: Battery) -> Option<Event> {
        if service.recheck_pending() {
            self.recheck_external = true;
            return None;
        }
        let current = self
            .read_external(service, self.external != LinePower::Offline)
            .await;
        let mut next = self.external;
        if !next.observe(current) {
            if next != LinePower::Offline
                || next == self.external
                || self.validate_external(service, current).await
            {
                self.external = next;
            }
            return None;
        }
        let percent =
            match tokio::time::timeout(DISPLAY_READ_TIMEOUT, display_charge(service, settings))
                .await
            {
                Ok(Ok(percent)) => percent,
                Ok(Err(error)) => {
                    warn_once(&mut self.warned_display, error);
                    None
                }
                Err(_) => {
                    warn_once(
                        &mut self.warned_display,
                        "reading UPower display battery timed out",
                    );
                    None
                }
            };
        if self.validate_external(service, current).await {
            self.external = next;
            current.event(percent)
        } else {
            None
        }
    }

    async fn recheck(&mut self, service: &mut Service, settings: Battery) -> Result<Vec<Event>> {
        let paths: Vec<_> = self
            .devices
            .iter_mut()
            .filter_map(|(path, entry)| std::mem::take(&mut entry.recheck).then(|| path.clone()))
            .collect();
        let mut events = Vec::new();
        for path in paths {
            events.extend(self.refresh(service, &path, settings).await?);
        }
        if std::mem::take(&mut self.recheck_external) {
            events.extend(self.external_change(service, settings).await);
        }
        Ok(events)
    }

    async fn signal(
        &mut self,
        service: &mut Service,
        message: Message,
        settings: Battery,
    ) -> Result<Vec<Event>> {
        let header = message.header();
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());
        let Some(path) = header.path() else {
            return Ok(Vec::new());
        };
        let (mut events, check_external) = match (interface, member) {
            (Some(UPOWER), Some("DeviceAdded" | "DeviceRemoved")) if path.as_str() == ROOT => {
                let device: OwnedObjectPath = message.body().deserialize()?;
                if device.as_str() == DISPLAY_DEVICE {
                    return Ok(Vec::new());
                }
                let previous_type = self.device_type(&device);
                let retry = self.unknown_supplies.remove(&device);
                if self.needs_baseline {
                    let events = self.baseline(service, settings).await?;
                    (
                        events,
                        previous_type == Some(LINE_POWER) || self.may_supply_power(&device),
                    )
                } else if member == Some("DeviceRemoved") {
                    self.devices.remove(&device);
                    (
                        Vec::new(),
                        retry || previous_type.is_none_or(|kind| kind == LINE_POWER),
                    )
                } else {
                    let events = self.refresh(service, &device, settings).await?;
                    (
                        events,
                        retry
                            || previous_type == Some(LINE_POWER)
                            || self.may_supply_power(&device),
                    )
                }
            }
            (Some(PROPERTIES), Some("PropertiesChanged"))
                if !matches!(path.as_str(), ROOT | DISPLAY_DEVICE) =>
            {
                let (interface, mut changed, invalidated): (String, Properties, Vec<String>) =
                    message.body().deserialize()?;
                if interface != DEVICE {
                    return Ok(Vec::new());
                }
                let check_external = self.unknown_supplies.contains(path)
                    || self.line_power_properties_changed(path, &changed, &invalidated);
                changed.retain(|key, _| KEYS.contains(&key.as_str()));
                let missing: Vec<_> = invalidated
                    .iter()
                    .map(String::as_str)
                    .filter(|key| KEYS.contains(key) && !changed.contains_key(*key))
                    .collect();
                let events = if changed.is_empty() && missing.is_empty() {
                    Vec::new()
                } else if self.needs_baseline {
                    self.baseline(service, settings).await?
                } else if let Some(entry) = self.devices.get_mut(path)
                    && device_kind(&entry.properties).is_some()
                {
                    if !missing.is_empty() {
                        let mut lookup = get_all(service, path.as_str()).await?;
                        let current =
                            service.owner_is_current().await? && !replaced(service, path)?;
                        if !current
                            && service.recheck_pending()
                            && missing.iter().any(|key| *key != "Model")
                        {
                            entry.recheck = true;
                        }
                        // GetAll can already include later changes. Only fill the holes
                        // in this signal, and leave queued deltas to their own turn.
                        for key in missing {
                            if current
                                && let Lookup::Found(properties) = &mut lookup
                                && !service.property_queued(path.as_str(), DEVICE, key)?
                                && let Some(value) = properties.remove(key)
                            {
                                changed.insert(key.to_owned(), value);
                            } else {
                                entry.percentage_pending |= key == "Percentage";
                                entry.properties.remove(key);
                            }
                        }
                    }
                    if changed.contains_key("Percentage") {
                        entry.percentage_pending = false;
                    }
                    if let (Some(before), Some(after)) =
                        (text(&entry.properties, "Serial"), text(&changed, "Serial"))
                        && before != after
                    {
                        entry.latch = Latch::default();
                    }
                    entry.properties.extend(changed);
                    entry
                        .evaluate(path.as_str(), settings, false)
                        .into_iter()
                        .collect()
                } else {
                    self.refresh(service, path, settings).await?
                };
                (events, check_external)
            }
            _ => return Ok(Vec::new()),
        };
        if check_external {
            events.extend(self.external_change(service, settings).await);
        }
        Ok(events)
    }
}

fn warn_once(warned: &mut bool, error: impl std::fmt::Display) {
    if !*warned {
        eprintln!("syschime: {error}");
        *warned = true;
    }
}

async fn device_paths(service: &Service) -> Result<Option<Vec<OwnedObjectPath>>> {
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
        Ok(reply) => reply,
        Err(error) if transient(&error) => return Ok(None),
        Err(error) => return Err(rpc_error("enumerating UPower devices", error)),
    };
    verify_sender(&reply, service.owner())?;
    let mut paths: Vec<OwnedObjectPath> = reply
        .body()
        .deserialize()
        .map_err(|_| anyhow!("invalid UPower EnumerateDevices reply"))?;
    paths.retain(|path| path.as_str() != DISPLAY_DEVICE);
    Ok(Some(paths))
}

fn discard_overlaps(
    service: &Service,
    path: &ObjectPath<'_>,
    properties: &mut Properties,
) -> Result<bool> {
    let mut percentage_pending = false;
    for key in [
        "Percentage",
        "WarningLevel",
        "BatteryLevel",
        "State",
        "IsPresent",
    ] {
        if service.property_repeated(path.as_str(), DEVICE, key)? {
            percentage_pending |= key == "Percentage";
            properties.remove(key);
        }
    }
    Ok(percentage_pending)
}

fn replaced(service: &Service, path: &ObjectPath<'_>) -> Result<bool> {
    service.queued_signal(|message| {
        let header = message.header();
        // A new owner can re-export the same battery while we enumerate it.
        // Only a removal ends the old path's lifetime; Serial detects replacements.
        Ok(header.interface().map(|name| name.as_str()) == Some(UPOWER)
            && header.path().map(|path| path.as_str()) == Some(ROOT)
            && header.member().map(|name| name.as_str()) == Some("DeviceRemoved")
            && message.body().deserialize::<OwnedObjectPath>()?.as_str() == path.as_str())
    })
}

async fn sample_external(
    service: &Service,
    unknown: &mut HashSet<OwnedObjectPath>,
    reading: &mut Option<OwnedObjectPath>,
) -> Result<LinePower> {
    let Some(paths) = device_paths(service).await? else {
        return Ok(LinePower::Unknown);
    };
    let mut external = LinePower::Offline;
    for path in paths {
        let path = reading.insert(path);
        let status = match get_all(service, path.as_str()).await? {
            Lookup::Found(properties) => LinePower::from_properties(&properties),
            Lookup::Missing | Lookup::Unavailable => LinePower::Unknown,
        };
        external = external.max(status);
        let path = reading.take();
        if status == LinePower::Unknown {
            unknown.extend(path);
        }
        if external == LinePower::Online {
            break;
        }
    }
    if external == LinePower::Online {
        unknown.clear();
    }
    Ok(external)
}

async fn display_charge(service: &Service, settings: Battery) -> Result<Option<f64>> {
    let Lookup::Found(properties) = get_all(service, DISPLAY_DEVICE).await? else {
        return Ok(None);
    };
    Ok((uint(&properties, "Type") == Some(2))
        .then(|| Reading::from_properties(&properties, settings)?.percent)
        .flatten())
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
            properties.retain(|key, _| key == ONLINE || KEYS.contains(&key.as_str()));
            Ok(if properties.is_empty() {
                Lookup::Missing
            } else {
                Lookup::Found(properties)
            })
        }
        Err(error) if confirmed_missing(&error, service.owner()) => Ok(Lookup::Missing),
        Err(error) if transient(&error) => Ok(Lookup::Unavailable),
        Err(error) => Err(rpc_error("reading UPower device properties", error)),
    }
}

fn confirmed_missing(error: &zbus::Error, owner: &str) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, reply) if matches!(name.as_str(),
        "org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownInterface")
        && verify_sender(reply, owner).is_ok())
}

fn rules() -> zbus::Result<Vec<MatchRule<'static>>> {
    let rule = || MatchRule::builder().msg_type(Type::Signal).sender(UPOWER);
    let mut rules = vec![
        rule()?
            .interface(PROPERTIES)?
            .member("PropertiesChanged")?
            .arg(0, DEVICE)?
            .build(),
    ];
    for member in ["DeviceAdded", "DeviceRemoved"] {
        rules.push(
            rule()?
                .path(ROOT)?
                .interface(UPOWER)?
                .member(member)?
                .build(),
        );
    }
    Ok(rules)
}

pub async fn run(tx: Tx, settings: Battery) -> Result<()> {
    let mut service = Service::with_rules(UPOWER, rules()?).await?;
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
            Update::Online => {
                monitor.external = LinePower::Unknown;
                monitor.recheck_external = false;
                monitor.baseline(&mut service, settings).await?
            }
            Update::Signal(_) if monitor.needs_baseline && service.recheck_pending() => Vec::new(),
            Update::Signal(message) => monitor.signal(&mut service, message, settings).await?,
            Update::Recheck if monitor.needs_baseline => {
                monitor.baseline(&mut service, settings).await?
            }
            Update::Recheck => monitor.recheck(&mut service, settings).await?,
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
    fn line_power_requires_a_line_device_and_a_valid_online_reading() {
        let line = |online| {
            Properties::from([("Type".into(), LINE_POWER.into()), (ONLINE.into(), online)])
        };
        assert_eq!(
            LinePower::from_properties(&line(true.into())),
            LinePower::Online
        );
        assert_eq!(
            LinePower::from_properties(&line(false.into())),
            LinePower::Offline
        );
        assert_eq!(
            LinePower::from_properties(&line(0_u32.into())),
            LinePower::Unknown
        );
        assert_eq!(
            LinePower::from_properties(&Properties::new()),
            LinePower::Unknown
        );
        let mut peripheral = properties(17, 1, 80.0);
        peripheral.insert(ONLINE.into(), true.into());
        assert_eq!(LinePower::from_properties(&peripheral), LinePower::Offline);
        assert_eq!(
            LinePower::Unknown.max(LinePower::Offline),
            LinePower::Unknown
        );
        assert_eq!(LinePower::Unknown.max(LinePower::Online), LinePower::Online);
    }

    #[test]
    fn line_power_notifies_once_per_confirmed_edge_and_seeds_each_generation() {
        use LinePower::{Offline, Online, Unknown};
        let mut last = LinePower::default();
        for (reading, edge) in [
            (Unknown, false),
            (Online, false),
            (Online, false),
            (Unknown, false),
            (Offline, true),
            (Offline, false),
            (Online, true),
        ] {
            assert_eq!(last.observe(reading), edge, "reading {reading:?}");
        }
        last = LinePower::default();
        assert!(!last.observe(Offline));
        assert!(last.observe(Online));
        let disconnected = Offline.event(None).unwrap();
        assert_eq!(disconnected.kind.id(), "power.external_disconnected");
        assert!(disconnected.body.is_empty());
        assert!(!disconnected.urgent);
        let connected = Online.event(Some(80.0)).unwrap();
        assert_eq!(connected.kind.id(), "power.external_connected");
        assert_eq!(connected.body, "Battery: 80.0%");
        assert!(!connected.urgent);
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
    fn early_system_critical_requires_confirmed_clear_and_charge_recovery() {
        let settings = Battery::default();
        let mut latch = Latch::default();
        for (percent, warning, expected) in [
            (Some(19.0), 4_u32, Some(Notice::Critical)),
            (Some(18.0), 4, None),
            (None, 1, None),
            (Some(20.0), 0, None),
            (Some(20.0), 5, None),
            (Some(19.9), 1, None),
            (Some(19.9), 4, None),
            (Some(20.0), 4, None),
            (Some(20.0), 1, None),
            (Some(20.0), 5, Some(Notice::Critical)),
            (Some(3.0), 1, None),
            (Some(6.0), 1, None),
            (Some(6.0), 4, None),
            (Some(7.0), 3, None),
            (Some(5.0), 1, Some(Notice::Critical)),
        ] {
            let mut props = properties(2, 2, percent.unwrap_or_default());
            if percent.is_none() {
                props.remove("Percentage");
            }
            props.insert("WarningLevel".into(), warning.into());
            let reading = Reading::from_properties(&props, settings).unwrap();
            assert_eq!(
                latch.update(&reading, settings, false),
                expected,
                "at {percent:?} with WarningLevel {warning}"
            );
        }
    }

    #[test]
    fn early_critical_can_recover_at_the_charge_ceiling_but_not_without_a_rise() {
        for (start, expected) in [(99.0, Some(Notice::Critical)), (100.0, None)] {
            let mut latch = Latch::default();
            let mut at = |percent, warning: u32| {
                let mut props = properties(2, 2, percent);
                props.insert("WarningLevel".into(), warning.into());
                let reading = Reading::from_properties(&props, SETTINGS).unwrap();
                latch.update(&reading, SETTINGS, false)
            };
            assert_eq!(at(start, 4), Some(Notice::Critical));
            assert_eq!(at(100.0, 1), Some(Notice::Full));
            assert_eq!(at(5.0, 1), expected, "minimum {start}%");
        }
    }

    #[test]
    fn early_critical_rearms_without_rearming_low_before_its_threshold() {
        let settings = Battery::default();
        let mut latch = Latch::default();
        for (percent, warning, expected) in [
            (15.0, 3_u32, Some(Notice::Low)),
            (14.0, 4, Some(Notice::Critical)),
            (16.0, 3, None),
            (14.0, 4, Some(Notice::Critical)),
            (16.0, 3, None),
            (15.0, 3, None),
            (17.0, 1, None),
            (15.0, 1, Some(Notice::Low)),
        ] {
            let mut props = properties(2, 2, percent);
            props.insert("WarningLevel".into(), warning.into());
            let reading = Reading::from_properties(&props, settings).unwrap();
            assert_eq!(
                latch.update(&reading, settings, false),
                expected,
                "at {percent} with WarningLevel {warning}"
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
        props.insert("Percentage".into(), 60.0.into());
        props.insert("BatteryLevel".into(), 6_u32.into());
        assert_eq!(evaluate(&mut latch, &props), None);
        props.insert("BatteryLevel".into(), 3_u32.into());
        assert_eq!(
            Reading::from_properties(&props, SETTINGS).unwrap().percent,
            None
        );
        assert_eq!(evaluate(&mut latch, &props), Some(Notice::Low));
        props.insert("WarningLevel".into(), 4_u32.into());
        assert_eq!(evaluate(&mut latch, &props), Some(Notice::Critical));
        props.insert("State".into(), 3_u32.into());
        assert_eq!(evaluate(&mut latch, &props), Some(Notice::Empty));
    }

    #[test]
    fn system_low_is_a_fallback_when_percentage_is_unavailable() {
        for percent in [None, Some(f64::NAN), Some(0.0)] {
            let mut props = properties(2, 0, percent.unwrap_or_default());
            if percent.is_none() {
                props.remove("Percentage");
            }
            props.insert("WarningLevel".into(), 3_u32.into());
            let reading = Reading::from_properties(&props, SETTINGS).unwrap();
            assert_eq!(reading.percent, None);
            assert_eq!(
                Latch::default().update(&reading, SETTINGS, false),
                Some(Notice::Low),
                "at {percent:?}"
            );
        }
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
                entry
                    .evaluate(PATH, SETTINGS, true)
                    .map(|event| event.kind.id()),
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
                (original.clone(), properties(2, 2, 4.0), false),
                (removed.clone(), properties(2, 2, 50.0), false),
            ],
            SETTINGS,
        );
        assert_eq!(
            initial
                .iter()
                .map(|event| event.kind.id())
                .collect::<Vec<_>>(),
            ["battery.critical"]
        );

        monitor.needs_baseline = true;
        let recovered = monitor.install_baseline(
            vec![
                (original.clone(), properties(2, 2, 4.0), false),
                (added.clone(), properties(2, 3, 0.0), false),
            ],
            SETTINGS,
        );
        assert_eq!(
            recovered
                .iter()
                .map(|event| event.kind.id())
                .collect::<Vec<_>>(),
            ["battery.empty"]
        );
        assert!(monitor.devices.contains_key(&original));
        assert!(monitor.devices.contains_key(&added));
        assert!(!monitor.devices.contains_key(&removed));
        assert!(!monitor.needs_baseline);
    }
}
