// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use zbus::{
    MatchRule, Message,
    message::Type,
    zvariant::{OwnedObjectPath, OwnedValue},
};

use crate::{
    bus::{Service, Update, transient, verify_sender},
    event::{Event, EventKind, Tx},
};

const NAME: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const DEVICES: &str = "/org/freedesktop/NetworkManager/Devices";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRED: &str = "org.freedesktop.NetworkManager.Device.Wired";
const WIFI: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const CHANGED: &str = "PropertiesChanged";
const STATE_CHANGED: &str = "StateChanged";

type Properties = HashMap<String, OwnedValue>;

#[derive(Clone, Copy)]
struct ConfigSpec {
    reference: &'static str,
    interface: &'static str,
    property: &'static str,
    version: &'static str,
}

const CONFIGS: [ConfigSpec; 4] = [
    ConfigSpec {
        reference: "Ip4Config",
        interface: "org.freedesktop.NetworkManager.IP4Config",
        property: "AddressData",
        version: "IPv4",
    },
    ConfigSpec {
        reference: "Ip6Config",
        interface: "org.freedesktop.NetworkManager.IP6Config",
        property: "AddressData",
        version: "IPv6",
    },
    ConfigSpec {
        reference: "Dhcp4Config",
        interface: "org.freedesktop.NetworkManager.DHCP4Config",
        property: "Options",
        version: "DHCPv4",
    },
    ConfigSpec {
        reference: "Dhcp6Config",
        interface: "org.freedesktop.NetworkManager.DHCP6Config",
        property: "Options",
        version: "DHCPv6",
    },
];

fn rules() -> zbus::Result<Vec<MatchRule<'static>>> {
    let rule = || MatchRule::builder().msg_type(Type::Signal).sender(NAME);
    let mut rules = vec![
        rule()?
            .path(ROOT)?
            .interface(NAME)?
            .member("DeviceAdded")?
            .build(),
        rule()?
            .path(ROOT)?
            .interface(NAME)?
            .member("DeviceRemoved")?
            .build(),
        rule()?
            .path_namespace(DEVICES)?
            .interface(DEVICE)?
            .member(STATE_CHANGED)?
            .build(),
    ];
    for interface in [NAME, DEVICE, WIRED, WIFI]
        .into_iter()
        .chain(CONFIGS.map(|spec| spec.interface))
    {
        rules.push(
            rule()?
                .path_namespace(ROOT)?
                .interface(PROPERTIES)?
                .member(CHANGED)?
                .arg(0, interface)?
                .build(),
        );
    }
    Ok(rules)
}

pub async fn run(tx: Tx) -> Result<()> {
    let mut service = Service::with_rules(NAME, rules()?).await?;
    let mut model = Model::default();
    let mut initial = true;
    loop {
        let update = tokio::select! {
            _ = tx.closed() => return Ok(()),
            update = service.next() => update?,
        };
        if initial && matches!(update, Update::Offline) {
            eprintln!(
                "warning: NetworkManager is unavailable on the system bus; install and start NetworkManager to receive network events"
            );
        }
        initial = false;
        let events = match update {
            Update::Offline => {
                model = Model::default();
                continue;
            }
            Update::Online | Update::Recheck => {
                let mut candidate = Model::baseline(&mut Reader {
                    service: &mut service,
                    initial: true,
                })
                .await?;
                if service.owner_is_current().await? {
                    candidate.discard_overlaps(&service)?;
                    model = candidate;
                } else {
                    model = Model::default();
                }
                continue;
            }
            Update::Signal(message) => {
                model
                    .on_signal(
                        &mut Reader {
                            service: &mut service,
                            initial: false,
                        },
                        &message,
                    )
                    .await?
            }
        };
        for event in events {
            if tx.send(event).await.is_err() {
                return Ok(());
            }
        }
    }
}

struct Reader<'a> {
    service: &'a mut Service,
    initial: bool,
}

impl Reader<'_> {
    async fn value(
        &mut self,
        path: &str,
        interface: &str,
        key: &str,
    ) -> Result<Option<OwnedValue>> {
        let value = self
            .read(path, PROPERTIES, "Get", &(interface, key))
            .await?;
        if !self.initial && self.service.property_queued(path, interface, key)? {
            return Ok(None);
        }
        Ok(value)
    }

    async fn read<T, B>(
        &mut self,
        path: &str,
        interface: &str,
        member: &str,
        body: &B,
    ) -> Result<Option<T>>
    where
        T: for<'de> zbus::zvariant::DynamicDeserialize<'de>,
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let Ok(result) = tokio::time::timeout(
            Duration::from_secs(5),
            self.service.connection().call_method(
                Some(self.service.owner()),
                path,
                Some(interface),
                member,
                body,
            ),
        )
        .await
        else {
            return Ok(None);
        };
        match result {
            Ok(message) => {
                verify_sender(&message, self.service.owner())
                    .with_context(|| format!("NetworkManager {interface}.{member}"))?;
                // Startup is one candidate, checked once after all its reads.
                if !self.initial
                    && (!self.service.owner_is_current().await? || self.removed(path)?)
                {
                    return Ok(None);
                }
                Ok(Some(message.body().deserialize()?))
            }
            Err(error)
                if transient(&error)
                    || matches!(&error, zbus::Error::MethodError(name, ..)
                        if name.as_str() == "org.freedesktop.NetworkManager.UnknownDevice") =>
            {
                Ok(None)
            }
            Err(error) => Err(crate::bus::rpc_error("NetworkManager request", error)),
        }
    }

    fn removed(&self, path: &str) -> Result<bool> {
        self.service.queued_signal(|message| {
            let header = message.header();
            Ok(header.interface().map(|name| name.as_str()) == Some(NAME)
                && header.member().map(|name| name.as_str()) == Some("DeviceRemoved")
                && message.body().deserialize::<OwnedObjectPath>()?.as_str() == path)
        })
    }

    fn reference_changed(&self, device: &str, spec: ConfigSpec) -> Result<bool> {
        Ok(!self.initial
            && (self.removed(device)?
                || self
                    .service
                    .property_queued(device, DEVICE, spec.reference)?))
    }

    async fn property<T>(&mut self, path: &str, interface: &str, key: &str) -> Result<Option<T>>
    where
        T: TryFrom<OwnedValue, Error = zbus::zvariant::Error>,
    {
        self.value(path, interface, key)
            .await?
            .map(T::try_from)
            .transpose()
            .with_context(|| format!("read NetworkManager {interface}.{key}"))
    }
}

#[derive(Default)]
struct Model {
    connectivity: Option<u32>,
    devices: HashMap<String, Device>,
    devices_seeded: bool,
}

impl Model {
    fn discard_overlaps(&mut self, service: &Service) -> Result<()> {
        if service.property_repeated(ROOT, NAME, "Connectivity")? {
            self.connectivity = None;
        }
        for (path, device) in &mut self.devices {
            if device.wired && service.property_repeated(path, WIRED, "Carrier")? {
                device.carrier = None;
            }
            if device.wifi && service.property_repeated(path, WIFI, "ActiveAccessPoint")? {
                device.access_point = None;
            }
            for (config, spec) in device.configs.iter_mut().zip(CONFIGS) {
                if config.path.is_some() && service.property_queued(path, DEVICE, spec.reference)? {
                    *config = Config::default();
                } else if let Some(reference) = &config.path
                    && service.property_repeated(
                        reference.as_str(),
                        spec.interface,
                        spec.property,
                    )?
                {
                    config.value = None;
                    config.pending = true;
                }
            }
        }
        Ok(())
    }

    async fn baseline(reader: &mut Reader<'_>) -> Result<Self> {
        let mut model = Self {
            connectivity: reader.property(ROOT, NAME, "Connectivity").await?,
            ..Self::default()
        };
        model.seed_devices(reader).await?;
        Ok(model)
    }

    async fn seed_devices(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        if self.devices_seeded {
            return Ok(());
        }
        if let Some(paths) = reader
            .read::<Vec<OwnedObjectPath>, _>(ROOT, NAME, "GetDevices", &())
            .await?
        {
            let mut complete = true;
            for path in paths {
                complete &= self.add_device(reader, path.as_str()).await?;
            }
            self.devices_seeded = complete;
        }
        Ok(())
    }

    async fn add_device(&mut self, reader: &mut Reader<'_>, path: &str) -> Result<bool> {
        if self.devices.contains_key(path) {
            return Ok(true);
        }
        let Some(device) = Device::baseline(reader, path).await? else {
            return Ok(false);
        };
        self.devices.insert(path.to_owned(), device);
        Ok(true)
    }

    fn connectivity_changed(&mut self, value: u32) -> Option<Event> {
        let body = match value {
            0 => "NetworkManager does not know the connectivity state",
            1 => "No network connectivity",
            2 => "Captive portal detected",
            3 => "Limited network connectivity",
            4 => "Full network connectivity",
            _ => return None,
        };
        replace_known(&mut self.connectivity, value)
            .then(|| Event::new(EventKind::NetworkConnectivity, "Network connectivity", body))
    }

    async fn on_signal(
        &mut self,
        reader: &mut Reader<'_>,
        message: &Message,
    ) -> Result<Vec<Event>> {
        let header = message.header();
        let (Some(path), Some(interface), Some(member)) =
            (header.path(), header.interface(), header.member())
        else {
            return Ok(Vec::new());
        };
        let mut events = Vec::new();
        match (interface.as_str(), member.as_str()) {
            (NAME, "DeviceAdded") if path.as_str() == ROOT => {
                let (device,): (OwnedObjectPath,) = message.body().deserialize()?;
                if !self.add_device(reader, device.as_str()).await? {
                    self.devices_seeded = false;
                }
            }
            (NAME, "DeviceRemoved") if path.as_str() == ROOT => {
                let (device,): (OwnedObjectPath,) = message.body().deserialize()?;
                self.devices.remove(device.as_str());
            }
            (DEVICE, STATE_CHANGED) if is_device_path(path.as_str()) => {
                if self.add_device(reader, path.as_str()).await?
                    && let Some(device) = self.devices.get_mut(path.as_str())
                {
                    let (new, old, reason): (u32, u32, u32) = message.body().deserialize()?;
                    events.extend(device.state_changed(new, old, reason));
                }
            }
            (PROPERTIES, CHANGED) => {
                let body = message.body();
                let (interface, changed, invalidated): (&str, Properties, Vec<&str>) =
                    body.deserialize()?;
                let mut changes = Changes {
                    changed,
                    invalidated,
                };
                let path = path.as_str();
                if interface == NAME && path == ROOT && changes.touches("Connectivity") {
                    if let Some(value) = changes.get(reader, ROOT, NAME, "Connectivity").await? {
                        events.extend(self.connectivity_changed(value));
                    }
                    self.seed_devices(reader).await?;
                } else if is_device_path(path)
                    && changes.affects_device(interface)
                    && self.add_device(reader, path).await?
                    && let Some(device) = self.devices.get_mut(path)
                {
                    device
                        .update(reader, path, interface, &mut changes, &mut events)
                        .await?;
                } else if let Some((index, spec)) = CONFIGS
                    .iter()
                    .enumerate()
                    .find(|(_, spec)| spec.interface == interface && changes.touches(spec.property))
                {
                    // A config can belong to more than one device. Read once and only
                    // if at least one device still references it.
                    let interested = |device: &Device| device.configs[index].references(path);
                    let needs_read = !changes.changed.contains_key(spec.property);
                    if !self.devices.values().any(interested) {
                        self.seed_devices(reader).await?;
                    }
                    if self.devices.values().any(interested)
                        && let Some(value) =
                            changes.read(reader, path, interface, spec.property).await?
                    {
                        let value = Arc::new(spec.decode(value)?);
                        for (device_path, device) in &mut self.devices {
                            if !interested(device)
                                || (needs_read && reader.reference_changed(device_path, *spec)?)
                            {
                                continue;
                            }
                            events.extend(device.configs[index].set(
                                &device.name,
                                *spec,
                                Arc::clone(&value),
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(events)
    }
}

fn is_device_path(path: &str) -> bool {
    path.strip_prefix(DEVICES)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

struct Changes<'a> {
    changed: Properties,
    invalidated: Vec<&'a str>,
}

impl Changes<'_> {
    fn touches(&self, key: &str) -> bool {
        self.changed.contains_key(key) || self.invalidated.contains(&key)
    }

    fn affects_device(&self, interface: &str) -> bool {
        match interface {
            WIRED => self.touches("Carrier"),
            WIFI => self.touches("ActiveAccessPoint"),
            DEVICE => CONFIGS.iter().any(|spec| self.touches(spec.reference)),
            _ => false,
        }
    }

    async fn read(
        &mut self,
        reader: &mut Reader<'_>,
        path: &str,
        interface: &str,
        key: &str,
    ) -> Result<Option<OwnedValue>> {
        if let Some(value) = self.changed.remove(key) {
            Ok(Some(value))
        } else if self.invalidated.contains(&key) {
            reader.value(path, interface, key).await
        } else {
            Ok(None)
        }
    }

    async fn get<T>(
        &mut self,
        reader: &mut Reader<'_>,
        path: &str,
        interface: &str,
        key: &str,
    ) -> Result<Option<T>>
    where
        T: TryFrom<OwnedValue, Error = zbus::zvariant::Error>,
    {
        self.read(reader, path, interface, key)
            .await?
            .map(T::try_from)
            .transpose()
            .with_context(|| format!("decode NetworkManager {key}"))
    }
}

struct Device {
    name: String,
    wifi: bool,
    wired: bool,
    state: Option<u32>,
    carrier: Option<bool>,
    access_point: Option<Option<OwnedObjectPath>>,
    configs: [Config; CONFIGS.len()],
}

#[derive(Debug, PartialEq)]
enum Association {
    Associated(OwnedObjectPath),
    Disassociated,
}

impl Device {
    async fn baseline(reader: &mut Reader<'_>, path: &str) -> Result<Option<Self>> {
        let Some(mut properties) = reader
            .read::<Properties, _>(path, PROPERTIES, "GetAll", &(DEVICE,))
            .await?
        else {
            return Ok(None);
        };
        let Some(name) = take::<String>(&mut properties, "Interface")? else {
            return Ok(None);
        };
        let device_type = take::<u32>(&mut properties, "DeviceType")?;
        let mut device = Self {
            wired: device_type == Some(1) && physical_ethernet(&name),
            wifi: device_type == Some(2),
            state: None,
            name,
            carrier: None,
            access_point: None,
            configs: Default::default(),
        };
        if device.wired {
            device.carrier = reader.property(path, WIRED, "Carrier").await?;
        }
        if device.wifi {
            device.access_point = reader
                .property(path, WIFI, "ActiveAccessPoint")
                .await?
                .map(non_root);
        }
        for (config, spec) in device.configs.iter_mut().zip(CONFIGS) {
            if let Some(reference) = take(&mut properties, spec.reference)? {
                config
                    .set_reference(reader, spec, path, &device.name, reference)
                    .await?;
            }
        }
        Ok(Some(device))
    }

    fn state_changed(&mut self, new: u32, old: u32, reason: u32) -> Option<Event> {
        // StateChanged already includes both ends. Don't seed from a newer
        // snapshot: that could hide a brief activation failure in this queue.
        if new == old || self.state.is_some_and(|known| known != old) {
            return None;
        }
        self.state = Some(new);
        match new {
            100 => Some(Event::new(
                EventKind::NetworkDeviceActivated,
                "Network connection activated",
                &self.name,
            )),
            120 => Some(
                Event::new(
                    EventKind::NetworkDeviceFailed,
                    "Network connection failed",
                    format!("{} (NetworkManager reason {reason})", self.name),
                )
                .critical(),
            ),
            _ => None,
        }
    }

    async fn update(
        &mut self,
        reader: &mut Reader<'_>,
        path: &str,
        interface: &str,
        changes: &mut Changes<'_>,
        events: &mut Vec<Event>,
    ) -> Result<()> {
        if interface == WIRED && self.wired {
            if let Some(present) = changes.get(reader, path, WIRED, "Carrier").await? {
                events.extend(self.carrier_changed(present));
            }
        } else if interface == WIFI && self.wifi {
            if let Some(reference) = changes.get(reader, path, WIFI, "ActiveAccessPoint").await?
                && let Some(change) = self.access_point_changed(reference)
            {
                let event = match change {
                    Association::Associated(ap) => {
                        let mut properties: Properties = reader
                            .read(ap.as_str(), PROPERTIES, "GetAll", &(AP,))
                            .await?
                            .unwrap_or_default();
                        let ssid: Option<Vec<u8>> = take(&mut properties, "Ssid")?;
                        let bssid: Option<String> = take(&mut properties, "HwAddress")?;
                        let mut body = format!("{}: {}", self.name, ssid_label(ssid.as_deref()));
                        if let Some(bssid) = bssid.filter(|address| !address.is_empty()) {
                            body.push_str(&format!(" ({bssid})"));
                        }
                        Event::new(EventKind::NetworkWifiAssociated, "Wi-Fi associated", body)
                    }
                    Association::Disassociated => Event::new(
                        EventKind::NetworkWifiDisassociated,
                        "Wi-Fi disassociated",
                        &self.name,
                    ),
                };
                events.push(event);
            }
        } else if interface == DEVICE {
            for (config, spec) in self.configs.iter_mut().zip(CONFIGS) {
                if let Some(reference) = changes.get(reader, path, DEVICE, spec.reference).await? {
                    events.extend(
                        config
                            .set_reference(reader, spec, path, &self.name, reference)
                            .await?,
                    );
                }
            }
        }
        Ok(())
    }

    fn carrier_changed(&mut self, value: bool) -> Option<Event> {
        replace_known(&mut self.carrier, value).then(|| {
            if value {
                Event::new(
                    EventKind::NetworkEthernetCarrierUp,
                    "Ethernet carrier detected",
                    &self.name,
                )
            } else {
                Event::new(
                    EventKind::NetworkEthernetCarrierDown,
                    "Ethernet carrier lost",
                    &self.name,
                )
            }
        })
    }

    fn access_point_changed(&mut self, reference: OwnedObjectPath) -> Option<Association> {
        let reference = non_root(reference);
        replace_known(&mut self.access_point, reference.clone()).then(|| match reference {
            Some(ap) => Association::Associated(ap),
            None => Association::Disassociated,
        })
    }
}

fn physical_ethernet(name: &str) -> bool {
    let name = Path::new(name);
    name.file_name()
        .is_some_and(|part| part == name.as_os_str())
        && Path::new("/sys/class/net")
            .join(name)
            .join("device")
            .exists()
}

fn take<T>(properties: &mut Properties, key: &str) -> Result<Option<T>>
where
    T: TryFrom<OwnedValue, Error = zbus::zvariant::Error>,
{
    properties
        .remove(key)
        .map(T::try_from)
        .transpose()
        .with_context(|| format!("decode NetworkManager {key}"))
}

fn non_root(path: OwnedObjectPath) -> Option<OwnedObjectPath> {
    (path.as_str() != "/").then_some(path)
}

fn replace_known<T: PartialEq>(current: &mut Option<T>, value: T) -> bool {
    let changed = current.as_ref().is_some_and(|old| *old != value);
    *current = Some(value);
    changed
}

fn ssid_label(bytes: Option<&[u8]>) -> String {
    let Some(bytes) = bytes.filter(|bytes| !bytes.is_empty()) else {
        return "unknown SSID".into();
    };
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|ch| if ch.is_control() { '\u{fffd}' } else { ch })
        .collect()
}

#[derive(Default)]
struct Config {
    path: Option<OwnedObjectPath>,
    value: Option<Arc<ConfigValue>>,
    pending: bool,
}

#[derive(PartialEq)]
enum ConfigValue {
    Addresses(BTreeSet<(IpAddr, u32)>),
    Dhcp(Option<Properties>),
}

impl ConfigSpec {
    fn empty(self) -> ConfigValue {
        if self.property == "AddressData" {
            ConfigValue::Addresses(BTreeSet::new())
        } else {
            ConfigValue::Dhcp(None)
        }
    }

    async fn read(self, reader: &mut Reader<'_>, path: &str) -> Result<Option<ConfigValue>> {
        reader
            .value(path, self.interface, self.property)
            .await?
            .map(|value| self.decode(value))
            .transpose()
    }

    fn decode(self, value: OwnedValue) -> Result<ConfigValue> {
        if self.property == "AddressData" {
            let rows =
                Vec::<Properties>::try_from(value).context("decode NetworkManager AddressData")?;
            rows.into_iter()
                .map(|mut row| {
                    let address: String =
                        take(&mut row, "address")?.context("NetworkManager address is missing")?;
                    let prefix: u32 = take(&mut row, "prefix")?
                        .context("NetworkManager address prefix is missing")?;
                    Ok((address.parse()?, prefix))
                })
                .collect::<Result<_>>()
                .map(ConfigValue::Addresses)
        } else {
            let options =
                Properties::try_from(value).context("decode NetworkManager DHCP options")?;
            Ok(ConfigValue::Dhcp(Some(options)))
        }
    }
}

impl Config {
    fn references(&self, path: &str) -> bool {
        self.path
            .as_ref()
            .is_some_and(|object| object.as_str() == path)
    }

    async fn set_reference(
        &mut self,
        reader: &mut Reader<'_>,
        spec: ConfigSpec,
        device_path: &str,
        device: &str,
        path: OwnedObjectPath,
    ) -> Result<Vec<Event>> {
        let path = non_root(path);
        if self.path == path && self.value.is_some() && !self.pending {
            return Ok(Vec::new());
        }
        self.path = path;
        let value = match &self.path {
            Some(path) => {
                let value = spec.read(reader, path.as_str()).await?;
                if reader.reference_changed(device_path, spec)? {
                    None
                } else {
                    value
                }
            }
            None => Some(spec.empty()),
        };
        self.pending = value.is_none();
        Ok(value.map_or_else(Vec::new, |value| self.set(device, spec, Arc::new(value))))
    }

    fn set(&mut self, device: &str, spec: ConfigSpec, value: Arc<ConfigValue>) -> Vec<Event> {
        self.pending = false;
        let mut events = Vec::new();
        match (self.value.as_deref(), value.as_ref()) {
            (Some(ConfigValue::Addresses(old)), ConfigValue::Addresses(new)) => {
                for (addresses, kind, title) in [
                    (
                        old.difference(new),
                        EventKind::NetworkIpLost,
                        "IP address lost",
                    ),
                    (
                        new.difference(old),
                        EventKind::NetworkIpAssigned,
                        "IP address assigned",
                    ),
                ] {
                    let addresses = addresses
                        .map(|(ip, prefix)| format!("{ip}/{prefix}"))
                        .collect::<Vec<_>>();
                    if !addresses.is_empty() {
                        events.push(Event::new(
                            kind,
                            title,
                            format!("{device} {}: {}", spec.version, addresses.join(", ")),
                        ));
                    }
                }
            }
            (Some(ConfigValue::Dhcp(old)), ConfigValue::Dhcp(new)) if old != new => {
                let (kind, title) = match (old.is_some(), new.is_some()) {
                    (false, true) => (
                        EventKind::NetworkDhcpAcquired,
                        "DHCP configuration acquired",
                    ),
                    (true, false) => (EventKind::NetworkDhcpLost, "DHCP configuration lost"),
                    _ => (EventKind::NetworkDhcpChanged, "DHCP configuration changed"),
                };
                events.push(Event::new(
                    kind,
                    title,
                    format!("{device} {}", spec.version),
                ));
            }
            _ => {}
        }
        self.value = Some(value);
        events
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::bus::tests::TestBus;

    const TEST_DEVICE: &str = "/org/freedesktop/NetworkManager/Devices/1";

    #[derive(Default)]
    struct TestManager {
        connectivity_reads: Arc<AtomicUsize>,
        device_reads: Arc<AtomicUsize>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl TestManager {
        #[zbus(property(emits_changed_signal = "invalidates"))]
        fn connectivity(&self) -> zbus::fdo::Result<u32> {
            if self.connectivity_reads.fetch_add(1, Ordering::Relaxed) == 0 {
                Ok(4)
            } else {
                Err(zbus::fdo::Error::NoReply("test property failure".into()))
            }
        }

        fn get_devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
            if self.device_reads.fetch_add(1, Ordering::Relaxed) == 0 {
                Err(zbus::fdo::Error::NoReply("test baseline failure".into()))
            } else {
                Ok(vec![OwnedObjectPath::try_from(TEST_DEVICE).unwrap()])
            }
        }
    }

    struct TestDevice;

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
    impl TestDevice {
        #[zbus(property)]
        fn interface(&self) -> &str {
            "test0"
        }

        #[zbus(property)]
        fn device_type(&self) -> u32 {
            1
        }
    }

    fn connectivity_signal(value: Option<u32>) -> Result<Message> {
        let changed: Properties = value
            .map(|value| ("Connectivity".into(), value.into()))
            .into_iter()
            .collect();
        let invalidated = if value.is_none() {
            vec!["Connectivity"]
        } else {
            vec![]
        };
        Ok(Message::signal(ROOT, PROPERTIES, CHANGED)?.build(&(NAME, changed, invalidated))?)
    }

    #[tokio::test]
    async fn transient_inventory_and_property_errors_recover_on_relevant_signals() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(8), async {
            let bus = TestBus::start().await?;
            let manager = TestManager::default();
            let connectivity_reads = Arc::clone(&manager.connectivity_reads);
            let device_reads = Arc::clone(&manager.device_reads);
            let _owner = zbus::connection::Builder::address(bus.address.as_str())?
                .serve_at(ROOT, manager)?
                .serve_at(TEST_DEVICE, TestDevice)?
                .name(NAME)?
                .build()
                .await?;
            let connection = zbus::connection::Builder::address(bus.address.as_str())?
                .build()
                .await?;
            let listen = zbus::connection::Builder::address(bus.address.as_str())?
                .build()
                .await?;
            let mut service = Service::subscribe(NAME, listen, connection, rules()?).await?;
            assert!(matches!(service.next().await?, Update::Online));
            let mut reader = Reader {
                service: &mut service,
                initial: false,
            };

            let mut model = Model::baseline(&mut reader).await?;
            assert!(!model.devices_seeded);
            assert!(model.devices.is_empty());
            assert_eq!(device_reads.load(Ordering::Relaxed), 1);

            let portal = model
                .on_signal(&mut reader, &connectivity_signal(Some(2))?)
                .await?;
            assert_eq!(portal[0].body, "Captive portal detected");
            assert!(model.devices_seeded);
            assert!(model.devices.contains_key(TEST_DEVICE));
            assert_eq!(device_reads.load(Ordering::Relaxed), 2);
            assert_eq!(
                connectivity_reads.load(Ordering::Relaxed),
                1,
                "typed changes must not use Get"
            );

            let unavailable = model
                .on_signal(&mut reader, &connectivity_signal(None)?)
                .await?;
            assert!(unavailable.is_empty());
            assert_eq!(connectivity_reads.load(Ordering::Relaxed), 2);
            let disconnected = model
                .on_signal(&mut reader, &connectivity_signal(Some(1))?)
                .await?;
            assert_eq!(disconnected[0].body, "No network connectivity");
            assert_eq!(device_reads.load(Ordering::Relaxed), 2);
            assert_eq!(connectivity_reads.load(Ordering::Relaxed), 2);
            bus.stop().await?;
            Ok(())
        })
        .await
        .context("private NetworkManager test timed out")?
    }

    fn device() -> Device {
        Device {
            name: "wlan0".to_owned(),
            wifi: true,
            wired: false,
            state: None,
            carrier: None,
            access_point: None,
            configs: Default::default(),
        }
    }

    #[test]
    fn carrier_seeds_silently_then_reports_edges_only() {
        let mut device = device();
        assert!(device.carrier_changed(false).is_none());
        assert_eq!(
            device.carrier_changed(true).unwrap().kind.id(),
            "network.ethernet.carrier_up"
        );
        assert!(device.carrier_changed(true).is_none());
        assert_eq!(
            device.carrier_changed(false).unwrap().kind.id(),
            "network.ethernet.carrier_down"
        );
    }

    #[test]
    fn tracks_association_roaming_and_disassociation_by_ap() {
        let mut device = device();
        let root = OwnedObjectPath::try_from("/").unwrap();
        let one = OwnedObjectPath::try_from("/ap/one").unwrap();
        let two = OwnedObjectPath::try_from("/ap/two").unwrap();
        assert_eq!(device.access_point_changed(root.clone()), None);
        assert_eq!(
            device.access_point_changed(one.clone()),
            Some(Association::Associated(one.clone()))
        );
        assert_eq!(device.access_point_changed(one), None);
        assert_eq!(
            device.access_point_changed(two.clone()),
            Some(Association::Associated(two))
        );
        assert_eq!(
            device.access_point_changed(root.clone()),
            Some(Association::Disassociated)
        );
        assert_eq!(device.access_point_changed(root), None);
        assert_eq!(ssid_label(Some(b"Home")), "Home");
        assert_eq!(ssid_label(Some(b"a\n\xff")), "a��");
        assert_eq!(ssid_label(Some(b"")), "unknown SSID");
    }

    #[test]
    fn retains_brief_failures_and_ignores_duplicate_or_stale_states() {
        let mut device = device();
        let failed = device.state_changed(120, 70, 5).unwrap();
        assert_eq!(failed.kind.id(), "network.device.failed");
        assert!(failed.urgent);
        assert!(device.state_changed(120, 70, 5).is_none());
        assert!(device.state_changed(100, 90, 0).is_none());
        assert!(device.state_changed(30, 120, 0).is_none());
        assert!(device.state_changed(90, 30, 0).is_none());
        let activated = device.state_changed(100, 90, 0).unwrap();
        assert_eq!(activated.kind.id(), "network.device.activated");
        assert!(!activated.urgent);
    }

    #[test]
    fn connectivity_is_seeded_and_reports_actual_nm_categories() {
        let mut model = Model::default();
        assert!(model.connectivity_changed(4).is_none());
        let captive = model.connectivity_changed(2).unwrap();
        assert_eq!(captive.kind.id(), "network.connectivity");
        assert_eq!(captive.body, "Captive portal detected");
        assert!(model.connectivity_changed(2).is_none());
        assert!(model.connectivity_changed(99).is_none());
        assert_eq!(
            model.connectivity_changed(4).unwrap().body,
            "Full network connectivity"
        );
    }

    #[test]
    fn config_updates_decode_address_and_lease_variants() -> Result<()> {
        use zbus::zvariant::{Str, Value};

        let rows: Vec<Properties> = vec![HashMap::from([
            ("address".into(), Str::from("2001:db8::1").into()),
            ("prefix".into(), 64_u32.into()),
        ])];
        let value = CONFIGS[1].decode(OwnedValue::try_from(Value::from(rows))?)?;
        let ConfigValue::Addresses(addresses) = value else {
            panic!("expected IP address data")
        };
        assert_eq!(addresses, BTreeSet::from([("2001:db8::1".parse()?, 64)]));

        let options: Properties = HashMap::from([("expiry".into(), 110_u32.into())]);
        let value = CONFIGS[2].decode(OwnedValue::from(options))?;
        let ConfigValue::Dhcp(Some(options)) = value else {
            panic!("expected DHCP options")
        };
        assert_eq!(u32::try_from(&options["expiry"])?, 110);
        Ok(())
    }

    #[test]
    fn address_deltas_are_order_insensitive_and_cover_both_families() {
        for (spec, first, second, prefix) in [
            (CONFIGS[0], "192.0.2.1", "192.0.2.2", 24),
            (CONFIGS[1], "2001:db8::1", "2001:db8::2", 64),
        ] {
            let mut config = Config::default();
            let value = |values: &[&str]| {
                Arc::new(ConfigValue::Addresses(
                    values
                        .iter()
                        .map(|value| (value.parse().unwrap(), prefix))
                        .collect(),
                ))
            };
            assert!(
                config
                    .set("wlan0", spec, value(&[first, second]))
                    .is_empty()
            );
            assert!(
                config
                    .set("wlan0", spec, value(&[second, first]))
                    .is_empty()
            );
            let lost = config.set("wlan0", spec, value(&[second]));
            assert_eq!(lost.len(), 1);
            assert_eq!(lost[0].kind.id(), "network.ip.lost");
            assert_eq!(
                lost[0].body,
                format!("wlan0 {}: {first}/{prefix}", spec.version)
            );
            let assigned = config.set("wlan0", spec, value(&[first, second]));
            assert_eq!(assigned.len(), 1);
            assert_eq!(assigned[0].kind.id(), "network.ip.assigned");
            assert_eq!(assigned[0].body, lost[0].body);
        }
    }

    #[test]
    fn dhcp_deduplicates_lease_contents_and_reports_acquire_change_and_loss() {
        let mut config = Config::default();
        let spec = CONFIGS[2];
        let lease = |expiry: u32| {
            Arc::new(ConfigValue::Dhcp(Some(HashMap::from([(
                "expiry".into(),
                expiry.into(),
            )]))))
        };
        assert!(config.set("eth0", spec, Arc::new(spec.empty())).is_empty());
        assert_eq!(
            config.set("eth0", spec, lease(100))[0].kind.id(),
            "network.dhcp.acquired"
        );
        assert!(config.set("eth0", spec, lease(100)).is_empty());
        assert_eq!(
            config.set("eth0", spec, lease(110))[0].kind.id(),
            "network.dhcp.changed"
        );
        assert_eq!(
            config.set("eth0", spec, Arc::new(spec.empty()))[0]
                .kind
                .id(),
            "network.dhcp.lost"
        );
        assert!(config.set("eth0", spec, Arc::new(spec.empty())).is_empty());
    }
}
