// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use zbus::{
    Message,
    fdo::ManagedObjects,
    names::OwnedInterfaceName,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue},
};

use crate::{
    bus::{Service, Update, transient, verify_sender},
    event::{Event, EventKind, Tx},
};

const BLUEZ: &str = "org.bluez";
const MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const ADAPTER_KEYS: &[&str] = &["Powered", "Alias", "Name", "Address"];
const DEVICE_KEYS: &[&str] = &["Connected", "Paired", "Adapter", "Alias", "Name", "Address"];

type Properties = HashMap<String, OwnedValue>;
type Interfaces = HashMap<OwnedInterfaceName, Properties>;

#[derive(Default)]
struct Object {
    properties: Properties,
}

impl Object {
    fn flag(&self, key: &str) -> Option<bool> {
        bool::try_from(self.properties.get(key)?).ok()
    }

    fn label<'a>(&'a self, path: &'a str) -> &'a str {
        ["Alias", "Name", "Address"]
            .iter()
            .filter_map(|key| <&str>::try_from(self.properties.get(*key)?).ok())
            .find(|value| !value.trim().is_empty())
            .unwrap_or_else(|| leaf(path))
    }

    fn adapter<'a>(&'a self, path: &'a str) -> Option<&'a str> {
        self.properties
            .get("Adapter")
            .and_then(|value| <&zbus::zvariant::ObjectPath<'_>>::try_from(value).ok())
            .map(|path| path.as_str())
            .or_else(|| path.rsplit_once('/').map(|(parent, _)| parent))
    }
}

fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[derive(Default)]
struct Monitor {
    adapters: HashMap<OwnedObjectPath, Object>,
    devices: HashMap<OwnedObjectPath, Object>,
    needs_baseline: bool,
}

impl Monitor {
    async fn baseline(&mut self, service: &Service) -> Result<()> {
        let reply = service
            .connection()
            .call_method(
                Some(service.owner()),
                "/",
                Some(MANAGER),
                "GetManagedObjects",
                &(),
            )
            .await;
        let objects = match reply {
            Ok(reply) => {
                verify_sender(&reply, service.owner())?;
                reply
                    .body()
                    .deserialize::<ManagedObjects>()
                    .map_err(|_| anyhow!("invalid BlueZ GetManagedObjects reply"))?
            }
            Err(error) if transient(&error) => {
                self.needs_baseline = true;
                return Ok(());
            }
            Err(error) => return Err(rpc_error("taking BlueZ object snapshot", error)),
        };
        *self = Self::default();
        for (path, interfaces) in objects {
            self.add(path, interfaces, false);
        }
        Ok(())
    }

    fn add(&mut self, path: OwnedObjectPath, mut interfaces: Interfaces, live: bool) -> Vec<Event> {
        let mut events = Vec::new();
        if let Some(mut properties) = interfaces.remove(ADAPTER)
            && let std::collections::hash_map::Entry::Vacant(entry) =
                self.adapters.entry(path.clone())
        {
            properties.retain(|key, _| ADAPTER_KEYS.contains(&key.as_str()));
            let object = Object { properties };
            if live {
                events.push(Event::new(
                    EventKind::BluetoothAdapterAdded,
                    "Bluetooth adapter added",
                    object.label(path.as_str()),
                ));
            }
            entry.insert(object);
        }
        if let Some(mut properties) = interfaces.remove(DEVICE)
            && let std::collections::hash_map::Entry::Vacant(entry) =
                self.devices.entry(path.clone())
        {
            properties.retain(|key, _| DEVICE_KEYS.contains(&key.as_str()));
            let object = Object { properties };
            // Paired devices are also exported when an adapter starts; that is not a new pairing.
            if live && object.flag("Connected") == Some(true) {
                events.push(device_event(
                    EventKind::BluetoothConnected,
                    "Bluetooth connected",
                    &object,
                    path.as_str(),
                ));
            }
            entry.insert(object);
        }
        events
    }

    async fn signal(&mut self, service: &Service, message: Message) -> Result<Vec<Event>> {
        let header = message.header();
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());
        let Some(path) = header.path() else {
            return Ok(Vec::new());
        };
        match (interface, member) {
            (Some(MANAGER), Some("InterfacesAdded")) if path.as_str() == "/" => {
                let (path, interfaces): (OwnedObjectPath, Interfaces) =
                    message.body().deserialize()?;
                if self.needs_baseline {
                    if interfaces.contains_key(ADAPTER) || interfaces.contains_key(DEVICE) {
                        self.baseline(service).await?;
                    }
                    return Ok(Vec::new());
                }
                Ok(self.add(path, interfaces, true))
            }
            (Some(MANAGER), Some("InterfacesRemoved")) if path.as_str() == "/" => {
                let (path, interfaces): (OwnedObjectPath, Vec<OwnedInterfaceName>) =
                    message.body().deserialize()?;
                if self.needs_baseline {
                    if interfaces
                        .iter()
                        .any(|name| matches!(name.as_str(), ADAPTER | DEVICE))
                    {
                        self.baseline(service).await?;
                    }
                    return Ok(Vec::new());
                }
                self.remove(service, &path, &interfaces).await
            }
            (Some(PROPERTIES), Some("PropertiesChanged")) => {
                let (interface, changed, invalidated): (String, Properties, Vec<String>) =
                    message.body().deserialize()?;
                self.changed(service, path, &interface, changed, &invalidated)
                    .await
            }
            (Some(DEVICE), Some("Disconnected")) => {
                if self.needs_baseline {
                    self.baseline(service).await?;
                }
                let body = message.body();
                let (reason, detail): (&str, &str) = body.deserialize()?;
                let label = self
                    .devices
                    .get(path)
                    .map_or_else(|| leaf(path.as_str()), |object| object.label(path.as_str()));
                Ok(disconnect_error(label, reason, detail)
                    .into_iter()
                    .collect())
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn remove(
        &mut self,
        service: &Service,
        path: &OwnedObjectPath,
        interfaces: &[OwnedInterfaceName],
    ) -> Result<Vec<Event>> {
        let mut events = Vec::new();
        if interfaces.iter().any(|name| name.as_str() == ADAPTER)
            && let Some(adapter) = self.adapters.remove(path)
        {
            self.devices.retain(|device_path, device| {
                device.adapter(device_path.as_str()) != Some(path.as_str())
            });
            events.push(Event::new(
                EventKind::BluetoothAdapterRemoved,
                "Bluetooth adapter removed",
                adapter.label(path.as_str()),
            ));
        }
        if interfaces.iter().any(|name| name.as_str() == DEVICE)
            && let Some(device) = self.devices.remove(path)
        {
            let (connected, paired) = (
                device.flag("Connected") == Some(true),
                device.flag("Paired") == Some(true),
            );
            if connected {
                events.push(device_event(
                    EventKind::BluetoothDisconnected,
                    "Bluetooth disconnected",
                    &device,
                    path.as_str(),
                ));
            }
            if paired {
                // RemoveDevice removes the Device1 object. Do not infer an unpair when
                // the whole adapter disappeared (the device removal can arrive first).
                let adapter = match device.adapter(path.as_str()) {
                    Some(adapter) => get_all(service, adapter, ADAPTER).await?,
                    None => Lookup::Missing,
                };
                if matches!(adapter, Lookup::Unavailable) {
                    self.needs_baseline = true;
                }
                if let Some(event) = paired_removal(&device, path.as_str(), adapter) {
                    events.push(event);
                }
            }
        }
        Ok(events)
    }

    async fn changed(
        &mut self,
        service: &Service,
        path: &ObjectPath<'_>,
        interface: &str,
        mut changed: Properties,
        invalidated: &[String],
    ) -> Result<Vec<Event>> {
        let keys = match interface {
            ADAPTER => ADAPTER_KEYS,
            DEVICE => DEVICE_KEYS,
            _ => return Ok(Vec::new()),
        };
        changed.retain(|key, _| keys.contains(&key.as_str()));
        let invalidated = invalidated.iter().any(|key| keys.contains(&key.as_str()));
        if changed.is_empty() && !invalidated {
            return Ok(Vec::new());
        }
        if self.needs_baseline {
            // The snapshot includes the triggering change; don't replay the delta on it.
            self.baseline(service).await?;
            return Ok(Vec::new());
        }
        let objects = if interface == ADAPTER {
            &mut self.adapters
        } else {
            &mut self.devices
        };
        let snapshot = if invalidated || !objects.contains_key(path) {
            let mut snapshot = match get_all(service, path.as_str(), interface).await? {
                Lookup::Found(properties) => properties,
                Lookup::Missing => return Ok(Vec::new()),
                Lookup::Unavailable => {
                    self.needs_baseline = true;
                    return Ok(Vec::new());
                }
            };
            snapshot.retain(|key, _| keys.contains(&key.as_str()));
            Some(snapshot)
        } else {
            None
        };
        let old = objects.get(path);
        let previous = (
            old.and_then(|object| object.flag("Powered")),
            old.and_then(|object| object.flag("Connected")),
            old.and_then(|object| object.flag("Paired")),
        );
        let object = objects.entry(path.to_owned().into()).or_default();
        if let Some(properties) = snapshot {
            *object = Object { properties };
        } else {
            object.properties.extend(changed);
        }
        Ok(transitions(interface, path.as_str(), previous, object))
    }
}

fn transitions(
    interface: &str,
    path: &str,
    previous: (Option<bool>, Option<bool>, Option<bool>),
    object: &Object,
) -> Vec<Event> {
    let mut events = Vec::new();
    if interface == ADAPTER {
        match (previous.0, object.flag("Powered")) {
            (Some(false), Some(true)) => events.push(device_event(
                EventKind::BluetoothAdapterPoweredOn,
                "Bluetooth adapter powered on",
                object,
                path,
            )),
            (Some(true), Some(false)) => events.push(device_event(
                EventKind::BluetoothAdapterPoweredOff,
                "Bluetooth adapter powered off",
                object,
                path,
            )),
            _ => {}
        }
    } else {
        match (previous.1, object.flag("Connected")) {
            (None | Some(false), Some(true)) => events.push(device_event(
                EventKind::BluetoothConnected,
                "Bluetooth connected",
                object,
                path,
            )),
            (Some(true), Some(false)) => events.push(device_event(
                EventKind::BluetoothDisconnected,
                "Bluetooth disconnected",
                object,
                path,
            )),
            _ => {}
        }
        match (previous.2, object.flag("Paired")) {
            (Some(false), Some(true)) => events.push(device_event(
                EventKind::BluetoothPaired,
                "Bluetooth paired",
                object,
                path,
            )),
            (Some(true), Some(false)) => events.push(device_event(
                EventKind::BluetoothUnpaired,
                "Bluetooth pairing removed",
                object,
                path,
            )),
            _ => {}
        }
    }
    events
}

fn device_event(kind: EventKind, title: &'static str, object: &Object, path: &str) -> Event {
    Event::new(kind, title, object.label(path))
}

fn disconnect_error(label: &str, reason: &str, detail: &str) -> Option<Event> {
    let description = match reason {
        "org.bluez.Reason.Timeout" => "Connection timed out",
        "org.bluez.Reason.Authentication" => "Authentication failed",
        "org.bluez.Reason.Unknown" => "Unknown disconnect reason",
        "org.bluez.Reason.Local" | "org.bluez.Reason.Remote" | "org.bluez.Reason.Suspend" => {
            return None;
        }
        "" => "Unknown disconnect reason",
        reason => reason,
    };
    let body = if detail.trim().is_empty() {
        format!("{label}: {description}")
    } else {
        format!("{label}: {description} ({detail})")
    };
    Some(Event::new(
        EventKind::BluetoothError,
        "Bluetooth connection error",
        body,
    ))
}

enum Lookup {
    Found(Properties),
    Missing,
    Unavailable,
}

fn paired_removal(device: &Object, path: &str, adapter: Lookup) -> Option<Event> {
    let (kind, title) = match adapter {
        Lookup::Found(_) => (EventKind::BluetoothUnpaired, "Bluetooth pairing removed"),
        Lookup::Missing => (
            EventKind::BluetoothDeviceRemoved,
            "Bluetooth device removed",
        ),
        Lookup::Unavailable => return None,
    };
    Some(device_event(kind, title, device, path))
}

async fn get_all(service: &Service, path: &str, interface: &str) -> Result<Lookup> {
    match service
        .connection()
        .call_method(
            Some(service.owner()),
            path,
            Some(PROPERTIES),
            "GetAll",
            &(interface,),
        )
        .await
    {
        Ok(reply) => {
            verify_sender(&reply, service.owner())?;
            let properties: Properties = reply
                .body()
                .deserialize()
                .map_err(|_| anyhow!("invalid BlueZ GetAll reply"))?;
            Ok(if properties.is_empty() {
                Lookup::Missing
            } else {
                Lookup::Found(properties)
            })
        }
        Err(error) if confirmed_missing(&error, service.owner()) => Ok(Lookup::Missing),
        Err(error) if transient(&error) => Ok(Lookup::Unavailable),
        Err(error) => Err(rpc_error("reading BlueZ properties", error)),
    }
}

fn confirmed_missing(error: &zbus::Error, owner: &str) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, reply) if matches!(name.as_str(),
        "org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownInterface" |
        "org.bluez.Error.DoesNotExist") && verify_sender(reply, owner).is_ok())
}

fn rpc_error(operation: &str, error: zbus::Error) -> anyhow::Error {
    // Error descriptions from a service can contain raw object identifiers.
    match error {
        zbus::Error::MethodError(name, ..) => anyhow!("{operation} ({name})"),
        _ => anyhow!("{operation} failed"),
    }
}

pub async fn run(tx: Tx) -> Result<()> {
    let mut service = Service::new(BLUEZ).await?;
    let mut monitor = Monitor::default();
    let mut initial = true;
    loop {
        let update = service.next().await?;
        match update {
            Update::Offline => {
                if initial {
                    eprintln!(
                        "syschime: BlueZ is unavailable; start bluetooth.service to enable Bluetooth monitoring."
                    );
                }
                monitor = Monitor::default();
            }
            Update::Online => {
                monitor = Monitor::default();
                monitor.baseline(&service).await?;
            }
            Update::Signal(message) => {
                for event in monitor.signal(&service, message).await? {
                    if tx.send(event).await.is_err() {
                        return Ok(());
                    }
                }
            }
            Update::Recheck => {}
        }
        initial = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/org/bluez/hci0/dev_00_00_00_00_00_00";

    fn device(connected: bool, paired: bool) -> Properties {
        HashMap::from([
            ("Connected".into(), connected.into()),
            ("Paired".into(), paired.into()),
            (
                "Alias".into(),
                OwnedValue::from(zbus::zvariant::Str::from("Headphones")),
            ),
        ])
    }

    fn kinds(events: &[Event]) -> Vec<&'static str> {
        events.iter().map(|event| event.kind.id()).collect()
    }

    #[test]
    fn startup_and_scan_discovery_are_quiet_but_live_connected_add_is_reported() {
        let mut monitor = Monitor::default();
        let path = OwnedObjectPath::try_from(PATH).unwrap();
        let interfaces = |connected, paired| {
            HashMap::from([(
                OwnedInterfaceName::try_from(DEVICE).unwrap(),
                device(connected, paired),
            )])
        };
        assert!(
            monitor
                .add(path.clone(), interfaces(true, true), false)
                .is_empty()
        );
        assert!(
            monitor
                .add(path.clone(), interfaces(true, true), true)
                .is_empty()
        );
        monitor.devices.clear();
        assert!(
            monitor
                .add(path.clone(), interfaces(false, false), true)
                .is_empty()
        );
        monitor.devices.clear();
        let events = monitor.add(path, interfaces(true, true), true);
        assert_eq!(kinds(&events), ["bluetooth.connected"]);
        assert_eq!(events[0].body, "Headphones");
    }

    #[test]
    fn connection_and_pairing_edges_are_independent_and_not_repeated() {
        let object = |connected, paired| Object {
            properties: device(connected, paired),
        };
        let before = |connected, paired| (None, Some(connected), Some(paired));
        assert_eq!(
            kinds(&transitions(
                DEVICE,
                PATH,
                before(false, false),
                &object(true, true)
            )),
            ["bluetooth.connected", "bluetooth.paired"]
        );
        assert!(transitions(DEVICE, PATH, before(true, true), &object(true, true)).is_empty());
        assert_eq!(
            kinds(&transitions(
                DEVICE,
                PATH,
                before(true, true),
                &object(false, true)
            )),
            ["bluetooth.disconnected"]
        );
        assert_eq!(
            kinds(&transitions(
                DEVICE,
                PATH,
                before(false, true),
                &object(false, false)
            )),
            ["bluetooth.unpaired"]
        );
        assert!(transitions(DEVICE, PATH, before(true, true), &Object::default()).is_empty());
    }

    #[test]
    fn expected_disconnects_are_not_errors() {
        for reason in ["Local", "Remote", "Suspend"] {
            assert!(
                disconnect_error("Mouse", &format!("org.bluez.Reason.{reason}"), "detail")
                    .is_none()
            );
        }
        let timeout = disconnect_error("Mouse", "org.bluez.Reason.Timeout", "link lost").unwrap();
        assert_eq!(timeout.kind.id(), "bluetooth.error");
        assert!(timeout.body.contains("link lost"));
        assert!(disconnect_error("Mouse", "org.bluez.Reason.Authentication", "").is_some());
    }

    #[test]
    fn adapter_power_reports_only_known_edges() {
        let path = "/org/bluez/hci0";
        for (old, new, expected) in [
            (None, false, None),
            (Some(false), false, None),
            (Some(false), true, Some("bluetooth.adapter.powered_on")),
            (Some(true), true, None),
            (Some(true), false, Some("bluetooth.adapter.powered_off")),
        ] {
            let object = Object {
                properties: HashMap::from([("Powered".into(), new.into())]),
            };
            let events = transitions(ADAPTER, path, (old, None, None), &object);
            assert_eq!(kinds(&events), expected.into_iter().collect::<Vec<_>>());
        }
    }

    #[test]
    fn unanswered_adapter_lookup_does_not_classify_paired_device_removal() {
        let object = Object {
            properties: device(false, true),
        };
        assert!(paired_removal(&object, PATH, Lookup::Unavailable).is_none());
        assert_eq!(
            paired_removal(&object, PATH, Lookup::Missing)
                .unwrap()
                .kind
                .id(),
            "bluetooth.device.removed"
        );
        assert_eq!(
            paired_removal(&object, PATH, Lookup::Found(Properties::new()))
                .unwrap()
                .kind
                .id(),
            "bluetooth.unpaired"
        );
    }
}
