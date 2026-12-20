use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use zbus::{
    Connection, MatchRule, Message,
    message::Type,
    zvariant::{OwnedObjectPath, OwnedValue},
};

use crate::{
    bus::{Service, Update},
    event::{Event, Tx},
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
            Update::Online => {
                model = Model::baseline(&Reader::new(&service)).await?;
                continue;
            }
            Update::Signal(message) => model.on_signal(&Reader::new(&service), &message).await?,
        };
        for event in events {
            if tx.send(event).await.is_err() {
                return Ok(());
            }
        }
    }
}

struct Reader<'a> {
    connection: &'a Connection,
    owner: &'a str,
}

impl<'a> Reader<'a> {
    fn new(service: &'a Service) -> Self {
        Self {
            connection: service.connection(),
            owner: service.owner(),
        }
    }

    async fn read<T, B>(
        &self,
        path: &str,
        interface: &str,
        member: &str,
        body: &B,
    ) -> Result<Option<T>>
    where
        T: for<'de> zbus::zvariant::DynamicDeserialize<'de>,
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            self.connection
                .call_method(Some(self.owner), path, Some(interface), member, body),
        )
        .await
        .with_context(|| format!("NetworkManager {interface}.{member} timed out"))?;
        match result {
            Ok(message) => {
                ensure!(
                    message
                        .header()
                        .sender()
                        .is_some_and(|sender| sender.as_str() == self.owner),
                    "NetworkManager {interface}.{member} reply came from an unexpected sender"
                );
                Ok(Some(message.body().deserialize()?))
            }
            Err(zbus::Error::MethodError(ref name, ..))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.UnknownObject"
                        | "org.freedesktop.DBus.Error.UnknownInterface"
                        | "org.freedesktop.DBus.Error.UnknownProperty"
                        | "org.freedesktop.DBus.Error.UnknownMethod"
                        | "org.freedesktop.DBus.Error.ServiceUnknown"
                        | "org.freedesktop.DBus.Error.NameHasNoOwner"
                        | "org.freedesktop.DBus.Error.NoReply"
                        | "org.freedesktop.NetworkManager.UnknownDevice"
                ) =>
            {
                Ok(None)
            }
            Err(error) => {
                Err(error).with_context(|| format!("NetworkManager {interface}.{member}"))
            }
        }
    }

    async fn property<T>(&self, path: &str, interface: &str, key: &str) -> Result<Option<T>>
    where
        T: TryFrom<OwnedValue, Error = zbus::zvariant::Error>,
    {
        self.read::<OwnedValue, _>(path, PROPERTIES, "Get", &(interface, key))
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
}

impl Model {
    async fn baseline(reader: &Reader<'_>) -> Result<Self> {
        let mut model = Self {
            connectivity: reader.property(ROOT, NAME, "Connectivity").await?,
            ..Self::default()
        };
        let paths: Option<Vec<OwnedObjectPath>> =
            reader.read(ROOT, NAME, "GetDevices", &()).await?;
        for path in paths.into_iter().flatten() {
            model.add_device(reader, path).await?;
        }
        Ok(model)
    }

    async fn add_device(&mut self, reader: &Reader<'_>, path: OwnedObjectPath) -> Result<()> {
        if !self.devices.contains_key(path.as_str())
            && let Some(device) = Device::baseline(reader, path.as_str()).await?
        {
            self.devices.insert(path.to_string(), device);
        }
        Ok(())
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
            .then(|| Event::new("network.connectivity", "Network connectivity", body))
    }

    async fn on_signal(&mut self, reader: &Reader<'_>, message: &Message) -> Result<Vec<Event>> {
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
                self.add_device(reader, device).await?;
            }
            (NAME, "DeviceRemoved") if path.as_str() == ROOT => {
                let (device,): (OwnedObjectPath,) = message.body().deserialize()?;
                self.devices.remove(device.as_str());
            }
            (DEVICE, STATE_CHANGED) => {
                if let Some(device) = self.devices.get_mut(path.as_str()) {
                    let (new, old, reason): (u32, u32, u32) = message.body().deserialize()?;
                    events.extend(device.state_changed(new, old, reason));
                }
            }
            (PROPERTIES, CHANGED) => {
                let body = message.body();
                let (interface, changed, invalidated): (&str, Properties, Vec<&str>) =
                    body.deserialize()?;
                let touches = |key| changed.contains_key(key) || invalidated.contains(&key);
                if interface == NAME && path.as_str() == ROOT && touches("Connectivity") {
                    if let Some(value) = reader.property(ROOT, NAME, "Connectivity").await? {
                        events.extend(self.connectivity_changed(value));
                    }
                } else if let Some(device) = self.devices.get_mut(path.as_str()) {
                    device
                        .update(reader, path.as_str(), interface, touches, &mut events)
                        .await?;
                } else if let Some((index, spec)) = CONFIGS
                    .iter()
                    .enumerate()
                    .find(|(_, spec)| spec.interface == interface && touches(spec.property))
                {
                    // A config can belong to more than one device. Read once and only
                    // if at least one device still references it.
                    let interested =
                        |device: &Device| device.configs[index].references(path.as_str());
                    if self.devices.values().any(interested)
                        && let Some(value) = spec.read(reader, path.as_str()).await?
                    {
                        let value = Arc::new(value);
                        for device in self
                            .devices
                            .values_mut()
                            .filter(|device| interested(device))
                        {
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
    async fn baseline(reader: &Reader<'_>, path: &str) -> Result<Option<Self>> {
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
                    .set_reference(reader, spec, &device.name, reference)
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
                "network.device.activated",
                "Network connection activated",
                &self.name,
            )),
            120 => Some(
                Event::new(
                    "network.device.failed",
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
        reader: &Reader<'_>,
        path: &str,
        interface: &str,
        touches: impl Fn(&'static str) -> bool,
        events: &mut Vec<Event>,
    ) -> Result<()> {
        if interface == WIRED && self.wired && touches("Carrier") {
            if let Some(present) = reader.property(path, WIRED, "Carrier").await? {
                events.extend(self.carrier_changed(present));
            }
        } else if interface == WIFI && self.wifi && touches("ActiveAccessPoint") {
            if let Some(reference) = reader.property(path, WIFI, "ActiveAccessPoint").await?
                && let Some(change) = self.access_point_changed(reference)
            {
                let event = match change {
                    Association::Associated(ap) => {
                        let ssid: Option<Vec<u8>> =
                            reader.property(ap.as_str(), AP, "Ssid").await?;
                        let bssid: Option<String> =
                            reader.property(ap.as_str(), AP, "HwAddress").await?;
                        let mut body = format!("{}: {}", self.name, ssid_label(ssid.as_deref()));
                        if let Some(bssid) = bssid.filter(|address| !address.is_empty()) {
                            body.push_str(&format!(" ({bssid})"));
                        }
                        Event::new("network.wifi.associated", "Wi-Fi associated", body)
                    }
                    Association::Disassociated => Event::new(
                        "network.wifi.disassociated",
                        "Wi-Fi disassociated",
                        &self.name,
                    ),
                };
                events.push(event);
            }
        } else if interface == DEVICE {
            for (config, spec) in self.configs.iter_mut().zip(CONFIGS) {
                if touches(spec.reference)
                    && let Some(reference) = reader.property(path, DEVICE, spec.reference).await?
                {
                    events.extend(
                        config
                            .set_reference(reader, spec, &self.name, reference)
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
                    "network.ethernet.carrier_up",
                    "Ethernet carrier detected",
                    &self.name,
                )
            } else {
                Event::new(
                    "network.ethernet.carrier_down",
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

    async fn read(self, reader: &Reader<'_>, path: &str) -> Result<Option<ConfigValue>> {
        if self.property == "AddressData" {
            let addresses: Option<Vec<Properties>> =
                reader.property(path, self.interface, self.property).await?;
            addresses
                .map(|rows| {
                    rows.into_iter()
                        .map(|mut row| {
                            let address: String = take(&mut row, "address")?
                                .context("NetworkManager address is missing")?;
                            let prefix: u32 = take(&mut row, "prefix")?
                                .context("NetworkManager address prefix is missing")?;
                            Ok((address.parse()?, prefix))
                        })
                        .collect::<Result<_>>()
                        .map(ConfigValue::Addresses)
                })
                .transpose()
        } else {
            let options: Option<Properties> =
                reader.property(path, self.interface, self.property).await?;
            Ok(options.map(|map| ConfigValue::Dhcp(Some(map))))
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
        reader: &Reader<'_>,
        spec: ConfigSpec,
        device: &str,
        path: OwnedObjectPath,
    ) -> Result<Vec<Event>> {
        self.path = non_root(path);
        let value = match &self.path {
            Some(path) => spec.read(reader, path.as_str()).await?,
            None => Some(spec.empty()),
        };
        Ok(value.map_or_else(Vec::new, |value| self.set(device, spec, Arc::new(value))))
    }

    fn set(&mut self, device: &str, spec: ConfigSpec, value: Arc<ConfigValue>) -> Vec<Event> {
        let mut events = Vec::new();
        match (self.value.as_deref(), value.as_ref()) {
            (Some(ConfigValue::Addresses(old)), ConfigValue::Addresses(new)) => {
                for (addresses, kind, title) in [
                    (old.difference(new), "network.ip.lost", "IP address lost"),
                    (
                        new.difference(old),
                        "network.ip.assigned",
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
                    (false, true) => ("network.dhcp.acquired", "DHCP configuration acquired"),
                    (true, false) => ("network.dhcp.lost", "DHCP configuration lost"),
                    _ => ("network.dhcp.changed", "DHCP configuration changed"),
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
    use super::*;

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
            device.carrier_changed(true).unwrap().kind,
            "network.ethernet.carrier_up"
        );
        assert!(device.carrier_changed(true).is_none());
        assert_eq!(
            device.carrier_changed(false).unwrap().kind,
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
        assert_eq!(failed.kind, "network.device.failed");
        assert!(failed.urgent);
        assert!(device.state_changed(120, 70, 5).is_none());
        assert!(device.state_changed(100, 90, 0).is_none());
        assert!(device.state_changed(30, 120, 0).is_none());
        assert!(device.state_changed(90, 30, 0).is_none());
        let activated = device.state_changed(100, 90, 0).unwrap();
        assert_eq!(activated.kind, "network.device.activated");
        assert!(!activated.urgent);
    }

    #[test]
    fn connectivity_is_seeded_and_reports_actual_nm_categories() {
        let mut model = Model::default();
        assert!(model.connectivity_changed(4).is_none());
        let captive = model.connectivity_changed(2).unwrap();
        assert_eq!(captive.kind, "network.connectivity");
        assert_eq!(captive.body, "Captive portal detected");
        assert!(model.connectivity_changed(2).is_none());
        assert!(model.connectivity_changed(99).is_none());
        assert_eq!(
            model.connectivity_changed(4).unwrap().body,
            "Full network connectivity"
        );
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
            assert_eq!(lost[0].kind, "network.ip.lost");
            assert_eq!(
                lost[0].body,
                format!("wlan0 {}: {first}/{prefix}", spec.version)
            );
            let assigned = config.set("wlan0", spec, value(&[first, second]));
            assert_eq!(assigned.len(), 1);
            assert_eq!(assigned[0].kind, "network.ip.assigned");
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
            config.set("eth0", spec, lease(100))[0].kind,
            "network.dhcp.acquired"
        );
        assert!(config.set("eth0", spec, lease(100)).is_empty());
        assert_eq!(
            config.set("eth0", spec, lease(110))[0].kind,
            "network.dhcp.changed"
        );
        assert_eq!(
            config.set("eth0", spec, Arc::new(spec.empty()))[0].kind,
            "network.dhcp.lost"
        );
        assert!(config.set("eth0", spec, Arc::new(spec.empty())).is_empty());
    }
}
