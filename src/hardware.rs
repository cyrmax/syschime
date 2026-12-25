// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use udev::EventType::{self, Add, Change, Remove};

use crate::event::{Event, EventKind, Tx};

const DRAIN_BATCH: usize = 64;
const RECENT_DEVICES: usize = 512;
const RECENT_REJECTED: usize = 32;
const OTHER_SUBSYSTEMS: [&str; 4] = ["input", "bluetooth", "pci", "rfkill"];

pub async fn run(tx: Tx) -> Result<()> {
    let mut builder = udev::MonitorBuilder::new()
        .context("creating udev monitor")?
        .match_subsystem_devtype("usb", "usb_device")?
        .match_subsystem_devtype("block", "disk")?;
    for subsystem in OTHER_SUBSYSTEMS {
        builder = builder.match_subsystem(subsystem)?;
    }
    let socket = builder.listen().context("listening for udev events")?;
    let fd = socket
        .as_fd()
        .try_clone_to_owned()
        .context("duplicating udev monitor descriptor")?;
    #[allow(deprecated, reason = "OwnedFd guarantees a valid, stable descriptor")]
    let readiness = AsyncFd::with_interest(fd, Interest::READABLE)
        .context("registering udev monitor with Tokio")?;
    // Subscribe first so changes during enumeration are queued by the monitor.
    let mut tracker = baseline().context("taking initial udev hardware snapshot")?;
    let mut notices = Vec::with_capacity(DRAIN_BATCH);

    loop {
        let mut ready = tokio::select! {
            biased;
            _ = tx.closed() => return Ok(()),
            ready = readiness.readable() => ready.context("waiting for udev events")?,
        };
        let mut drained = false;
        for _ in 0..DRAIN_BATCH {
            let device = match ready.try_io(|_| {
                // libudev sets errno when receive returns NULL; udev exposes only Option.
                socket.iter().next().ok_or_else(io::Error::last_os_error)
            }) {
                Ok(Ok(device)) => device,
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(err)) => return Err(err).context("receiving udev event"),
                Err(_) => {
                    drained = true;
                    break;
                }
            };
            if let Some(seen) = observe(&device, device.event_type(), false) {
                let path = seen.path;
                let action = seen.action;
                if let Some(event) = tracker.handle(seen) {
                    notices.push(Notice::new(event, path, action));
                }
            }
        }
        drop(ready);
        coalesce(&mut notices);
        for notice in notices.drain(..).filter(|notice| !notice.suppress) {
            if tx.send(notice.event).await.is_err() {
                return Ok(());
            }
        }
        if !drained {
            // Keep the readiness bit while there may still be messages queued.
            tokio::task::yield_now().await;
        }
    }
}

fn baseline() -> Result<Tracker> {
    let mut enumerator = udev::Enumerator::new()?;
    for subsystem in ["usb", "block"].into_iter().chain(OTHER_SUBSYSTEMS) {
        enumerator.match_subsystem(subsystem)?;
    }
    let mut tracker = Tracker::default();
    for device in enumerator.scan_devices()? {
        if let Some(seen) = observe(&device, Add, true) {
            tracker.seed(seen);
        }
    }
    Ok(tracker)
}

struct Notice {
    event: Event,
    related_usb: Option<PathBuf>,
    action: EventType,
    usb_parent: bool,
    suppress: bool,
}

impl Notice {
    fn new(event: Event, path: &Path, action: EventType) -> Self {
        let usb_parent = matches!(event.kind, EventKind::UsbAdded | EventKind::UsbRemoved);
        let related_usb = if usb_parent {
            Some(path.to_owned())
        } else if matches!(
            event.kind,
            EventKind::HardwareJoystickAdded | EventKind::HardwareJoystickRemoved
        ) {
            joystick_usb_parent(path).map(Path::to_owned)
        } else {
            None
        };
        Self {
            event,
            related_usb,
            action,
            usb_parent,
            suppress: false,
        }
    }
}

fn joystick_usb_parent(path: &Path) -> Option<&Path> {
    path.ancestors().find_map(|interface| {
        let parent = interface.parent()?;
        let (port, interface_id) = interface.file_name()?.to_str()?.split_once(':')?;
        let (configuration, number) = interface_id.split_once('.')?;
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        (digits(configuration)
            && digits(number)
            && parent.file_name()?.to_str()? == port
            && port.contains('-'))
        .then_some(parent)
    })
}

fn coalesce(notices: &mut [Notice]) {
    // Prefer the joystick edge for a related USB edge seen in this drain batch.
    // Never suppress the joystick: it may be behind a persistent receiver.
    for i in 0..notices.len() {
        let notice = &notices[i];
        if !notice.usb_parent {
            continue;
        }
        let peers = notices
            .iter()
            .enumerate()
            .filter(|(index, other)| *index != i && other.related_usb == notice.related_usb);
        // Don't try to pair across multiple USB edges for the same port.
        let (another_parent, joystick) =
            peers.fold((false, false), |(another, joystick), (_, other)| {
                (
                    another || other.usb_parent,
                    joystick || (!other.usb_parent && other.action == notice.action),
                )
            });
        notices[i].suppress = joystick && !another_parent;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Category {
    Usb,
    UsbStorage,
    Disk,
    Joystick,
    Bluetooth,
    Pci,
    Rfkill,
}

fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

fn usb_storage_only(interfaces: &str) -> Option<bool> {
    let mut has_storage = false;
    for interface in interfaces.split(':').filter(|part| !part.is_empty()) {
        if interface.len() != 6 || !interface.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if !interface.starts_with("08") {
            return Some(false);
        }
        has_storage = true;
    }
    has_storage.then_some(true)
}

fn category(
    subsystem: &str,
    devtype: Option<&str>,
    sysname: &str,
    path: &Path,
    joystick: bool,
    usb_storage: bool,
) -> Option<Category> {
    let virtual_device = path.starts_with("/sys/devices/virtual");
    let via_usb = || {
        path.components().any(|part| {
            part.as_os_str()
                .to_str()
                .is_some_and(|name| numbered(name, "usb"))
        })
    };
    match subsystem {
        "usb" if devtype == Some("usb_device") && !numbered(sysname, "usb") => {
            Some(if usb_storage {
                Category::UsbStorage
            } else {
                Category::Usb
            })
        }
        "block" if devtype == Some("disk") && !virtual_device => Some(Category::Disk),
        "input"
            if joystick
                && numbered(sysname, "event")
                && (!virtual_device || path.starts_with("/sys/devices/virtual/misc/uhid")) =>
        {
            Some(Category::Joystick)
        }
        "bluetooth" if numbered(sysname, "hci") && !virtual_device && !via_usb() => {
            Some(Category::Bluetooth)
        }
        "pci" if !virtual_device => Some(Category::Pci),
        "rfkill" => Some(Category::Rfkill),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct UsbState {
    authorized: Option<bool>,
    configuration: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RadioState {
    Unblocked,
    SoftwareBlocked,
    HardwareBlocked,
}

fn radio_state(soft: Option<bool>, hard: Option<bool>) -> Option<RadioState> {
    match (soft, hard) {
        (_, Some(true)) => Some(RadioState::HardwareBlocked),
        (Some(true), Some(false)) => Some(RadioState::SoftwareBlocked),
        (Some(false), Some(false)) => Some(RadioState::Unblocked),
        _ => None,
    }
}

fn observe_radio<'a>(
    snapshot: bool,
    property: impl Fn(&str) -> Option<&'a str>,
    attr: impl Fn(&str) -> Option<&'a str>,
) -> Signal {
    // The kernel puts the state at emission time in the event. Sysfs may have
    // advanced by the time we receive it; enumeration has no event payload.
    if !snapshot {
        let state = match property("RFKILL_STATE") {
            Some("0") => Some(RadioState::SoftwareBlocked),
            Some("1") => Some(RadioState::Unblocked),
            Some("2") => Some(RadioState::HardwareBlocked),
            _ => None,
        };
        if let Some(state) = state {
            return Signal::Radio(state);
        }
    }
    radio_state(parse_bit(attr("soft")), parse_bit(attr("hard")))
        .map_or(Signal::None, Signal::Radio)
}

#[derive(Clone, Copy, Debug, Default)]
struct Media {
    present: Option<bool>,
    changed: bool,
    sequence: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default)]
enum Signal {
    #[default]
    None,
    Usb(UsbState),
    Media(Media),
    Radio(RadioState),
}

struct Observation<'a> {
    action: EventType,
    path: &'a Path,
    sysname: &'a str,
    category: Option<Category>,
    label: Option<String>,
    signal: Signal,
}

fn observe(device: &udev::Device, action: EventType, snapshot: bool) -> Option<Observation<'_>> {
    if !matches!(action, Add | Remove | Change) {
        return None;
    }
    let property = |key: &str| device.property_value(key).and_then(OsStr::to_str);
    let attr = |key: &str| device.attribute_value(key).and_then(OsStr::to_str);
    let subsystem = device.subsystem()?.to_str()?;
    let devtype = device.devtype().and_then(OsStr::to_str);
    let sysname = device.sysname().to_str()?;
    let path = device.syspath();
    let usb_storage = subsystem == "usb"
        && property("ID_USB_INTERFACES")
            .and_then(usb_storage_only)
            .unwrap_or_else(|| action != Remove && attr("bDeviceClass") == Some("08"));
    let category = category(
        subsystem,
        devtype,
        sysname,
        path,
        subsystem == "input" && property("ID_INPUT_JOYSTICK") == Some("1"),
        usb_storage,
    );
    if category.is_none() && action != Remove {
        return None;
    }

    let signal = if action == Remove {
        Signal::None
    } else {
        match category {
            Some(Category::Usb | Category::UsbStorage) => Signal::Usb(UsbState {
                authorized: parse_bit(attr("authorized")),
                configuration: attr("bConfigurationValue").and_then(|value| match value.trim() {
                    "" => Some(0),
                    value => value.parse().ok(),
                }),
            }),
            Some(Category::Disk) => observe_media(property),
            Some(Category::Rfkill) => observe_radio(snapshot, property, attr),
            _ => Signal::None,
        }
    };
    let label = category.and_then(|category| {
        let hardware_label = || match category {
            Category::Usb | Category::UsbStorage => attr("product"),
            Category::Disk => attr("device/model"),
            Category::Joystick => attr("device/name"),
            Category::Rfkill => property("RFKILL_NAME").or_else(|| attr("name")),
            _ => None,
        };
        // Sysfs attributes normally aren't accessible on remove; udev properties can survive.
        property("ID_MODEL_FROM_DATABASE")
            .and_then(clean_label)
            .or_else(|| {
                (action != Remove)
                    .then(hardware_label)
                    .flatten()
                    .and_then(clean_label)
            })
            .or_else(|| {
                property("ID_MODEL").and_then(|model| clean_label(&model.replace('_', " ")))
            })
    });
    Some(Observation {
        action,
        path,
        sysname,
        category,
        label,
        signal,
    })
}

fn observe_media<'a>(property: impl Fn(&str) -> Option<&'a str>) -> Signal {
    Signal::Media(Media {
        // 60-cdrom_id.rules skips the media probe on an eject request.
        present: (property("ID_CDROM") == Some("1")
            && property("DISK_EJECT_REQUEST").is_none_or(str::is_empty))
        .then(|| property("ID_CDROM_MEDIA") == Some("1")),
        changed: property("DISK_MEDIA_CHANGE") == Some("1"),
        sequence: property("DISKSEQ").and_then(|value| value.parse().ok()),
    })
}

fn parse_bit(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        Some("0") => Some(false),
        Some("1") => Some(true),
        _ => None,
    }
}

fn clean_label(text: &str) -> Option<String> {
    let label: String = text
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    (!label.is_empty()).then_some(label)
}

#[derive(Default)]
struct Tracker {
    recent: VecDeque<(PathBuf, DeviceState)>,
    rejected: VecDeque<(PathBuf, DeviceState)>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Retention {
    Tombstone,
    Pci,
    Active,
}

struct DeviceState {
    category: Category,
    label: Option<String>,
    last_presence: Option<EventType>,
    from_snapshot: bool,
    usb: UsbState,
    media_present: Option<bool>,
    last_media_sequence: Option<u64>,
    radio: Option<RadioState>,
}

impl DeviceState {
    fn new(category: Category) -> Self {
        Self {
            category,
            label: None,
            last_presence: None,
            from_snapshot: false,
            usb: UsbState::default(),
            media_present: None,
            last_media_sequence: None,
            radio: None,
        }
    }

    fn describe(&self, sysname: &str) -> String {
        match self.label.as_deref() {
            Some(label) if label != sysname => format!("{label} ({sysname})"),
            _ => sysname.to_owned(),
        }
    }

    fn retention(&self) -> Retention {
        match (self.last_presence, self.category) {
            (Some(Remove), _) => Retention::Tombstone,
            (_, Category::Pci) => Retention::Pci,
            _ => Retention::Active,
        }
    }

    fn process(&mut self, seen: Observation<'_>) -> Option<Event> {
        let action = seen.action;
        if self.last_presence == Some(action)
            || (action == Change && self.last_presence == Some(Remove))
        {
            if action == Add && self.from_snapshot {
                // This queued add overlapped enumeration. Use its richer metadata,
                // but don't announce a device already represented by the snapshot.
                self.from_snapshot = false;
                if seen.category == Some(Category::UsbStorage) {
                    self.category = Category::UsbStorage;
                }
                if seen.label.is_some() {
                    self.label = seen.label;
                }
                self.seed_signal(seen.signal);
            }
            return None;
        }
        if action == Add && self.last_presence == Some(Remove) {
            *self = Self::new(seen.category?);
        }
        if seen.label.is_some() && (action != Remove || self.label.is_none()) {
            self.label = seen.label;
        }
        match action {
            Add | Remove => {
                if action == Add {
                    self.seed_signal(seen.signal);
                }
                let event = self.presence_event(action, seen.sysname);
                if action == Remove {
                    *self = Self::new(self.category);
                }
                self.last_presence = Some(action);
                event
            }
            Change => self.update_signal(seen.signal, seen.sysname),
            _ => None,
        }
    }

    fn seed_signal(&mut self, signal: Signal) {
        match signal {
            Signal::Usb(usb) => {
                update_known(&mut self.usb.authorized, usb.authorized);
                update_known(&mut self.usb.configuration, usb.configuration);
            }
            Signal::Media(media) => {
                update_known(&mut self.media_present, media.present);
            }
            Signal::Radio(radio) => self.radio = Some(radio),
            Signal::None => {}
        }
    }

    fn presence_event(&self, action: EventType, sysname: &str) -> Option<Event> {
        let (kind, title) = match (self.category, action) {
            (Category::Usb, Add) => (EventKind::UsbAdded, "USB device connected"),
            (Category::Usb, Remove) => (EventKind::UsbRemoved, "USB device disconnected"),
            (Category::Disk, Add) => (EventKind::StorageAdded, "Disk connected"),
            (Category::Disk, Remove) => (EventKind::StorageRemoved, "Disk disconnected"),
            (Category::Joystick, Add) => (EventKind::HardwareJoystickAdded, "Joystick connected"),
            (Category::Joystick, Remove) => {
                (EventKind::HardwareJoystickRemoved, "Joystick disconnected")
            }
            (Category::Bluetooth, Add) => (
                EventKind::HardwareBluetoothAdded,
                "Bluetooth controller added",
            ),
            (Category::Bluetooth, Remove) => (
                EventKind::HardwareBluetoothRemoved,
                "Bluetooth controller removed",
            ),
            (Category::Pci, Add) => (EventKind::HardwarePciAdded, "PCI device added"),
            (Category::Pci, Remove) => (EventKind::HardwarePciRemoved, "PCI device removed"),
            _ => return None,
        };
        Some(Event::new(kind, title, self.describe(sysname)))
    }

    fn update_signal(&mut self, signal: Signal, sysname: &str) -> Option<Event> {
        let (kind, title, detail) = match signal {
            Signal::Usb(usb) => {
                let mut details = Vec::new();
                if transition(&mut self.usb.authorized, usb.authorized) {
                    details.push(if self.usb.authorized == Some(true) {
                        "Authorized".to_owned()
                    } else {
                        "Not authorized".to_owned()
                    });
                }
                if let Some(configuration) = usb
                    .configuration
                    .filter(|value| transition(&mut self.usb.configuration, Some(*value)))
                {
                    details.push(match configuration {
                        0 => "Not configured".to_owned(),
                        value => format!("Configuration {value}"),
                    });
                }
                if details.is_empty() {
                    return None;
                }
                (
                    EventKind::UsbChanged,
                    "USB device state changed",
                    details.join("; "),
                )
            }
            Signal::Media(media) => {
                if matches!((media.sequence, self.last_media_sequence), (Some(next), Some(last)) if next < last)
                {
                    return None;
                }
                let previous = self.media_present;
                let changed = update_known(&mut self.media_present, media.present);
                let new_pulse = media.changed
                    && (media.sequence.is_none() || media.sequence != self.last_media_sequence);
                if media.changed && media.sequence.is_some() {
                    self.last_media_sequence = media.sequence;
                }
                let detail = match (media.present, changed, previous.is_some() || new_pulse) {
                    (Some(true), true, true) => "Media inserted",
                    (Some(false), true, true) => "Media removed",
                    (None, _, _) if new_pulse => "Media changed",
                    (_, _, _) if new_pulse && media.sequence.is_some() => "Media changed",
                    _ => return None,
                };
                (
                    EventKind::StorageMediaChanged,
                    "Disk media changed",
                    detail.to_owned(),
                )
            }
            Signal::Radio(radio) => {
                if !transition(&mut self.radio, Some(radio)) {
                    return None;
                }
                let detail = match radio {
                    RadioState::Unblocked => "Unblocked",
                    RadioState::SoftwareBlocked => "Blocked by software",
                    RadioState::HardwareBlocked => "Blocked by hardware switch",
                };
                (
                    EventKind::HardwareRfkillChanged,
                    "Radio switch changed",
                    detail.to_owned(),
                )
            }
            Signal::None => return None,
        };
        Some(Event::new(
            kind,
            title,
            format!("{}: {detail}", self.describe(sysname)),
        ))
    }
}

fn update_known<T: Copy + PartialEq>(current: &mut Option<T>, next: Option<T>) -> bool {
    if next.is_none() || next == *current {
        return false;
    }
    *current = next;
    true
}

fn transition<T: Copy + PartialEq>(current: &mut Option<T>, next: Option<T>) -> bool {
    let known = current.is_some();
    update_known(current, next) && known
}

impl Tracker {
    fn retain(&mut self, path: PathBuf, state: DeviceState) {
        if self.recent.len() == RECENT_DEVICES {
            // Evict the oldest entry in the least valuable class, but don't
            // let tombstones or PCI traffic displace higher-priority state.
            let mut priority = state.retention();
            let mut victim = None;
            for (index, (_, previous)) in self.recent.iter().enumerate() {
                let candidate = previous.retention();
                if candidate < priority || (candidate == priority && victim.is_none()) {
                    priority = candidate;
                    victim = Some(index);
                    if priority == Retention::Tombstone {
                        break;
                    }
                }
            }
            let Some(victim) = victim else {
                // Remember recent rejected paths for deduplication without
                // displacing any active entry in the main cache.
                if self.rejected.len() == RECENT_REJECTED {
                    self.rejected.pop_front();
                }
                self.rejected.push_back((path, state));
                return;
            };
            self.recent.remove(victim);
        }
        self.recent.push_back((path, state));
    }

    fn seed(&mut self, seen: Observation<'_>) {
        let Some(category) = seen.category else {
            return;
        };
        let mut state = DeviceState::new(category);
        state.label = seen.label;
        state.last_presence = Some(Add);
        state.from_snapshot = true;
        state.seed_signal(seen.signal);
        self.retain(seen.path.to_owned(), state);
    }

    fn handle(&mut self, seen: Observation<'_>) -> Option<Event> {
        if let Some(index) = self.recent.iter().position(|(path, _)| path == seen.path) {
            let (path, mut state) = self
                .recent
                .remove(index)
                .expect("index came from this queue");
            let event = state.process(seen);
            self.recent.push_back((path, state));
            return event;
        }
        let (path, mut state) =
            if let Some(index) = self.rejected.iter().position(|(path, _)| path == seen.path) {
                self.rejected
                    .remove(index)
                    .expect("index came from this queue")
            } else {
                let category = seen.category?;
                if seen.action == Change && matches!(seen.signal, Signal::None) {
                    return None;
                }
                (seen.path.to_owned(), DeviceState::new(category))
            };
        let event = state.process(seen);
        self.retain(path, state);
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(action: EventType, category: Option<Category>, signal: Signal) -> Observation<'static> {
        Observation {
            action,
            path: Path::new("/sys/devices/example"),
            sysname: "example0",
            category,
            label: None,
            signal,
        }
    }

    #[test]
    fn physical_devices_not_duplicate_nodes() {
        let usb = Path::new("/sys/devices/pci0000:00/usb2/2-1");
        let local = Path::new("/sys/devices/pci0000:00/0000:00:1f.0");
        assert_eq!(
            category("usb", Some("usb_device"), "2-1", usb, false, false),
            Some(Category::Usb)
        );
        assert_eq!(
            category("usb", Some("usb_device"), "usb2", usb, false, false),
            None
        );
        assert_eq!(
            category("usb", Some("usb_interface"), "2-1:1.0", usb, false, false),
            None
        );
        assert_eq!(
            category("block", Some("disk"), "sdb", usb, false, false),
            Some(Category::Disk)
        );
        assert_eq!(
            category("block", Some("disk"), "nvme0n1", local, false, false),
            Some(Category::Disk)
        );
        assert_eq!(
            category("block", Some("partition"), "sdb1", usb, false, false),
            None
        );
        assert_eq!(
            category(
                "block",
                Some("disk"),
                "loop0",
                Path::new("/sys/devices/virtual/block/loop0"),
                false,
                false
            ),
            None
        );
        assert_eq!(
            category("input", None, "event8", local, true, false),
            Some(Category::Joystick)
        );
        assert_eq!(category("input", None, "event8", local, false, false), None);
        assert_eq!(category("input", None, "js0", local, true, false), None);
        assert_eq!(
            category("bluetooth", None, "hci0", local, false, false),
            Some(Category::Bluetooth)
        );
        assert_eq!(category("bluetooth", None, "hci0", usb, false, false), None);
        assert_eq!(
            category("bluetooth", None, "hci0:1", local, false, false),
            None
        );
        assert_eq!(
            category("pci", None, "0000:00:1f.0", local, false, false),
            Some(Category::Pci)
        );
    }

    #[test]
    fn joystick_event_nodes_can_hotplug_behind_existing_transports() {
        for path in [
            "/sys/devices/pci0000:00/usb2/2-1/2-1:1.0/0003:046D:C52B.0001/0003:046D:4001.0002/input/input8/event8",
            "/sys/devices/virtual/misc/uhid/0005:054C:09CC.0001/input/input8/event8",
        ] {
            let path = Path::new(path);
            let joystick = category("input", None, "event8", path, true, false);
            assert_eq!(joystick, Some(Category::Joystick), "{}", path.display());
            let mut tracker = Tracker::default();
            let mut receiver = seen(Add, Some(Category::Usb), Signal::None);
            receiver.path = Path::new("/sys/devices/pci0000:00/usb2/2-1");
            tracker.seed(receiver);
            let mut add = seen(Add, joystick, Signal::None);
            add.path = path;
            assert_eq!(
                tracker.handle(add).unwrap().kind.id(),
                "hardware.joystick_added"
            );
            let mut remove = seen(Remove, None, Signal::None);
            remove.path = path;
            assert_eq!(
                tracker.handle(remove).unwrap().kind.id(),
                "hardware.joystick_removed"
            );
        }
        assert_eq!(
            category(
                "input",
                None,
                "event8",
                Path::new("/sys/devices/virtual/input/input8/event8"),
                true,
                false
            ),
            None
        );
    }

    #[test]
    fn coalescing_picks_joystick_over_only_its_matching_usb_edge() {
        let parent = Path::new("/sys/devices/pci0000:00/usb2/2-1");
        let other_parent = Path::new("/sys/devices/pci0000:00/usb2/2-10");
        let child = Path::new(
            "/sys/devices/pci0000:00/usb2/2-1/2-1:1.0/0003:054C:09CC.0001/input/input8/event8",
        );
        let notice = |kind, path, action| Notice::new(Event::new(kind, "", ""), path, action);
        let mut adds = [
            notice(EventKind::UsbAdded, parent, Add),
            notice(EventKind::UsbAdded, other_parent, Add),
            notice(EventKind::HardwareJoystickAdded, child, Add),
        ];
        coalesce(&mut adds);
        assert!(adds[0].suppress);
        assert!(!adds[1].suppress);
        assert!(!adds[2].suppress);

        let mut removals = [
            notice(EventKind::HardwareJoystickRemoved, child, Remove),
            notice(EventKind::UsbRemoved, parent, Remove),
        ];
        coalesce(&mut removals);
        assert!(!removals[0].suppress);
        assert!(removals[1].suppress);

        let mut independent = [
            notice(EventKind::UsbAdded, parent, Add),
            notice(EventKind::HardwareJoystickRemoved, child, Remove),
        ];
        coalesce(&mut independent);
        assert!(independent.iter().all(|notice| !notice.suppress));

        let mut rapid_replug = [
            notice(EventKind::UsbRemoved, parent, Remove),
            notice(EventKind::HardwareJoystickRemoved, child, Remove),
            notice(EventKind::UsbAdded, parent, Add),
        ];
        coalesce(&mut rapid_replug);
        assert!(rapid_replug.iter().all(|notice| !notice.suppress));
    }

    #[test]
    fn quiet_snapshot_seeds_power_state_and_removal_identity() {
        let mut tracker = Tracker::default();
        let usb = |action, authorized| {
            seen(
                action,
                Some(Category::Usb),
                Signal::Usb(UsbState {
                    authorized,
                    configuration: Some(1),
                }),
            )
        };
        let radio = |action, state| {
            let mut observed = seen(action, Some(Category::Rfkill), Signal::Radio(state));
            observed.path = Path::new("/sys/devices/example/rfkill0");
            observed
        };
        let mut storage = seen(Add, Some(Category::UsbStorage), Signal::None);
        storage.path = Path::new("/sys/devices/usb3/3-1");
        let mut disk = seen(Add, Some(Category::Disk), Signal::None);
        disk.path = Path::new("/sys/devices/usb3/3-1/block/sdb");
        disk.sysname = "sdb";
        disk.label = Some("Existing drive".to_owned());

        tracker.seed(usb(Add, Some(true)));
        tracker.seed(radio(Add, RadioState::Unblocked));
        tracker.seed(storage);
        tracker.seed(disk);

        assert!(tracker.handle(usb(Change, Some(true))).is_none());
        assert!(
            tracker
                .handle(radio(Change, RadioState::Unblocked))
                .is_none()
        );
        assert_eq!(
            tracker.handle(usb(Change, Some(false))).unwrap().kind.id(),
            "usb.changed"
        );
        assert_eq!(
            tracker
                .handle(radio(Change, RadioState::HardwareBlocked))
                .unwrap()
                .kind
                .id(),
            "hardware.rfkill_changed"
        );
        let mut remove_parent = seen(Remove, Some(Category::Usb), Signal::None);
        remove_parent.path = Path::new("/sys/devices/usb3/3-1");
        assert!(tracker.handle(remove_parent).is_none());
        let mut remove_disk = seen(Remove, Some(Category::Disk), Signal::None);
        remove_disk.path = Path::new("/sys/devices/usb3/3-1/block/sdb");
        remove_disk.sysname = "sdb";
        let removed = tracker.handle(remove_disk).unwrap();
        assert_eq!(removed.kind.id(), "storage.removed");
        assert_eq!(removed.body, "Existing drive (sdb)");
    }

    #[test]
    fn startup_overlap_is_quiet_without_losing_removal_and_replug() {
        let mut tracker = Tracker::default();
        let mut snapshot = seen(Add, Some(Category::Usb), Signal::None);
        snapshot.label = Some("Snapshot".to_owned());
        tracker.seed(snapshot);
        let mut queued_add = seen(Add, Some(Category::Usb), Signal::None);
        queued_add.label = Some("Initialized".to_owned());
        assert!(tracker.handle(queued_add).is_none());
        let removed = tracker
            .handle(seen(Remove, Some(Category::Usb), Signal::None))
            .unwrap();
        assert_eq!(removed.body, "Initialized (example0)");
        assert_eq!(
            tracker
                .handle(seen(Add, Some(Category::Usb), Signal::None))
                .unwrap()
                .kind
                .id(),
            "usb.added"
        );

        let mut outside_snapshot = seen(Add, Some(Category::Usb), Signal::None);
        outside_snapshot.path = Path::new("/sys/devices/usb2/2-1");
        assert_eq!(
            tracker.handle(outside_snapshot).unwrap().kind.id(),
            "usb.added"
        );
    }

    #[test]
    fn first_known_usb_or_rfkill_state_without_a_baseline_is_silent() {
        let mut tracker = Tracker::default();
        let usb = |authorized| {
            seen(
                Change,
                Some(Category::Usb),
                Signal::Usb(UsbState {
                    authorized: Some(authorized),
                    ..UsbState::default()
                }),
            )
        };
        assert!(tracker.handle(usb(true)).is_none());
        assert_eq!(tracker.handle(usb(false)).unwrap().kind.id(), "usb.changed");

        let radio = |state| {
            let mut observed = seen(Change, Some(Category::Rfkill), Signal::Radio(state));
            observed.path = Path::new("/sys/devices/example/rfkill0");
            observed
        };
        assert!(tracker.handle(radio(RadioState::Unblocked)).is_none());
        assert_eq!(
            tracker
                .handle(radio(RadioState::HardwareBlocked))
                .unwrap()
                .kind
                .id(),
            "hardware.rfkill_changed"
        );
    }

    #[test]
    fn storage_only_usb_uses_disk_notifications_and_keeps_composite_devices() {
        assert_eq!(usb_storage_only(":080650:080662:"), Some(true));
        assert_eq!(usb_storage_only(":080650:030102:"), Some(false));
        assert_eq!(usb_storage_only(":"), None);
        assert_eq!(usb_storage_only(":08oops:"), None);
        let mut tracker = Tracker::default();
        let path = Path::new("/sys/devices/usb3/3-1");
        let storage = category("usb", Some("usb_device"), "3-1", path, false, true);
        assert!(tracker.handle(seen(Add, storage, Signal::None)).is_none());
        // A remove may no longer carry ID_USB_INTERFACES.
        assert!(
            tracker
                .handle(seen(Remove, Some(Category::Usb), Signal::None))
                .is_none()
        );
        let mut disk = seen(Add, Some(Category::Disk), Signal::None);
        disk.path = Path::new("/sys/devices/usb3/3-1/block/sdb");
        assert_eq!(tracker.handle(disk).unwrap().kind.id(), "storage.added");
    }

    #[test]
    fn removal_recovers_label_and_category_then_allows_replug() {
        let mut tracker = Tracker::default();
        let mut add = seen(Add, Some(Category::Joystick), Signal::None);
        add.label = Some("My Controller".to_owned());
        assert_eq!(
            tracker.handle(add).unwrap().kind.id(),
            "hardware.joystick_added"
        );
        assert!(
            tracker
                .handle(seen(Add, Some(Category::Joystick), Signal::None))
                .is_none()
        );
        let removed = tracker.handle(seen(Remove, None, Signal::None)).unwrap();
        assert_eq!(removed.kind.id(), "hardware.joystick_removed");
        assert_eq!(removed.body, "My Controller (example0)");
        assert!(
            tracker
                .handle(seen(Remove, Some(Category::Joystick), Signal::None))
                .is_none()
        );
        let mut replug = seen(Add, Some(Category::Bluetooth), Signal::None);
        replug.label = Some("New Controller".to_owned());
        let added = tracker.handle(replug).unwrap();
        assert_eq!(added.kind.id(), "hardware.bluetooth_added");
        assert_eq!(added.body, "New Controller (example0)");
    }

    #[test]
    fn usb_changes_are_concrete_state_transitions() {
        let mut tracker = Tracker::default();
        let usb = |action, authorized, configuration| {
            seen(
                action,
                Some(Category::Usb),
                Signal::Usb(UsbState {
                    authorized,
                    configuration,
                }),
            )
        };
        assert_eq!(
            tracker
                .handle(usb(Add, Some(true), Some(1)))
                .unwrap()
                .kind
                .id(),
            "usb.added"
        );
        assert!(tracker.handle(usb(Change, Some(true), Some(1))).is_none());
        assert!(tracker.handle(usb(Change, None, None)).is_none());
        assert!(tracker.handle(usb(Change, Some(true), Some(1))).is_none());
        let changed = tracker.handle(usb(Change, Some(false), Some(0))).unwrap();
        assert_eq!(changed.kind.id(), "usb.changed");
        assert_eq!(changed.body, "example0: Not authorized; Not configured");
        assert!(tracker.handle(usb(Change, Some(false), Some(0))).is_none());
        assert_eq!(
            tracker.handle(usb(Remove, None, None)).unwrap().kind.id(),
            "usb.removed"
        );
        assert!(tracker.handle(usb(Change, Some(true), Some(1))).is_none());
    }

    #[test]
    fn media_changes_require_state_or_explicit_kernel_signal() {
        let mut tracker = Tracker::default();
        let disk = |action, present, changed, sequence| {
            seen(
                action,
                Some(Category::Disk),
                Signal::Media(Media {
                    present,
                    changed,
                    sequence,
                }),
            )
        };
        assert_eq!(
            tracker
                .handle(disk(Add, Some(false), false, Some(99)))
                .unwrap()
                .kind
                .id(),
            "storage.added"
        );
        assert!(
            tracker
                .handle(disk(Change, Some(false), false, Some(99)))
                .is_none()
        );
        let inserted = tracker
            .handle(disk(Change, Some(true), true, Some(100)))
            .unwrap();
        assert_eq!(inserted.kind.id(), "storage.media_changed");
        assert_eq!(inserted.body, "example0: Media inserted");
        assert!(
            tracker
                .handle(disk(Change, Some(true), true, Some(100)))
                .is_none()
        );
        assert_eq!(
            tracker
                .handle(disk(Change, Some(false), false, Some(100)))
                .unwrap()
                .body,
            "example0: Media removed"
        );
        assert!(
            tracker
                .handle(disk(Change, None, false, Some(101)))
                .is_none()
        );
        assert_eq!(
            tracker
                .handle(disk(Change, None, true, Some(101)))
                .unwrap()
                .body,
            "example0: Media changed"
        );
        assert!(
            tracker
                .handle(disk(Change, None, true, Some(101)))
                .is_none()
        );
        assert!(
            tracker
                .handle(disk(Change, Some(true), true, Some(100)))
                .is_none()
        );
        assert!(
            tracker
                .handle(disk(Change, None, true, Some(101)))
                .is_none()
        );
        assert_eq!(
            tracker
                .handle(disk(Remove, None, false, None))
                .unwrap()
                .kind
                .id(),
            "storage.removed"
        );
    }

    #[test]
    fn first_optical_snapshot_without_a_media_signal_is_not_a_transition() {
        let mut tracker = Tracker::default();
        let disk = |present| {
            seen(
                Change,
                Some(Category::Disk),
                Signal::Media(Media {
                    present: Some(present),
                    ..Media::default()
                }),
            )
        };
        assert!(tracker.handle(disk(true)).is_none());
        assert_eq!(
            tracker.handle(disk(false)).unwrap().body,
            "example0: Media removed"
        );
    }

    #[test]
    fn eject_request_does_not_confirm_optical_media_removal() {
        let disk = |action, properties: &[(&str, &str)]| {
            let signal = observe_media(|key| {
                properties
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| *value)
            });
            seen(action, Some(Category::Disk), signal)
        };
        let mut tracker = Tracker::default();
        tracker.seed(disk(Add, &[("ID_CDROM", "1"), ("ID_CDROM_MEDIA", "1")]));
        assert!(
            tracker
                .handle(disk(
                    Change,
                    &[("ID_CDROM", "1"), ("DISK_EJECT_REQUEST", "1")]
                ))
                .is_none()
        );
        assert_eq!(
            tracker
                .handle(disk(
                    Change,
                    &[("ID_CDROM", "1"), ("DISK_MEDIA_CHANGE", "1")]
                ))
                .unwrap()
                .body,
            "example0: Media removed"
        );
    }

    #[test]
    fn rfkill_preserves_queued_edges_when_sysfs_has_already_advanced() {
        let mut tracker = Tracker::default();
        let radio = |action, snapshot, event_state| {
            let signal = observe_radio(
                snapshot,
                |key| (key == "RFKILL_STATE").then_some(event_state),
                |_| Some("0"),
            );
            seen(action, Some(Category::Rfkill), signal)
        };
        // A database value from a past event is not the current snapshot.
        tracker.seed(radio(Add, true, "2"));
        for (value, expected) in [
            ("0", "example0: Blocked by software"),
            ("1", "example0: Unblocked"),
        ] {
            assert_eq!(
                tracker
                    .handle(radio(Change, false, value))
                    .map(|event| event.body),
                Some(expected.to_owned()),
                "queued RFKILL_STATE={value}"
            );
        }
    }

    #[test]
    fn rfkill_reads_sysfs_only_without_valid_live_state() {
        assert!(matches!(
            observe_radio(
                false,
                |_| Some("2"),
                |_| panic!("read sysfs for a valid event")
            ),
            Signal::Radio(RadioState::HardwareBlocked)
        ));
        assert!(matches!(
            observe_radio(
                false,
                |_| Some("invalid"),
                |key| (key == "hard").then_some("1")
            ),
            Signal::Radio(RadioState::HardwareBlocked)
        ));
        assert!(matches!(
            observe_radio(false, |_| None, |_| None),
            Signal::None
        ));
        assert!(matches!(
            observe_radio(true, |_| Some("1"), |_| None),
            Signal::None
        ));
    }

    #[test]
    fn full_cache_keeps_active_radio_over_live_pci() {
        let mut tracker = Tracker::default();
        let radio = |action, state| seen(action, Some(Category::Rfkill), Signal::Radio(state));
        tracker.seed(radio(Add, RadioState::Unblocked));
        for index in 0..RECENT_DEVICES {
            let path = PathBuf::from(format!("/sys/devices/pci/{index}"));
            let mut pci = seen(Add, Some(Category::Pci), Signal::None);
            pci.path = &path;
            if index < RECENT_DEVICES - 1 {
                tracker.seed(pci);
            } else {
                assert_eq!(tracker.handle(pci).unwrap().kind.id(), "hardware.pci_added");
            }
        }
        assert_eq!(tracker.recent.len(), RECENT_DEVICES);
        assert_eq!(
            tracker
                .handle(radio(Change, RadioState::SoftwareBlocked))
                .map(|event| event.kind.id()),
            Some("hardware.rfkill_changed")
        );
    }

    fn full_active_cache() -> Tracker {
        let mut tracker = Tracker::default();
        for index in 0..RECENT_DEVICES {
            let path = PathBuf::from(format!("/sys/devices/usb/{index}"));
            tracker.seed(Observation {
                path: &path,
                ..seen(Add, Some(Category::Usb), Signal::None)
            });
        }
        tracker
    }

    #[test]
    fn full_active_cache_deduplicates_unretained_pci_and_reports_replug() {
        let mut tracker = full_active_cache();
        let pci = |action, category| seen(action, category, Signal::None);
        let added = || pci(Add, Some(Category::Pci));
        assert_eq!(
            tracker.handle(added()).unwrap().kind.id(),
            "hardware.pci_added"
        );
        assert!(tracker.handle(added()).is_none());
        assert_eq!(
            tracker.handle(pci(Remove, None)).unwrap().kind.id(),
            "hardware.pci_removed"
        );
        assert!(tracker.handle(pci(Remove, Some(Category::Pci))).is_none());
        assert_eq!(
            tracker.handle(added()).unwrap().kind.id(),
            "hardware.pci_added"
        );
        assert!(tracker.handle(added()).is_none());
        assert!(
            tracker
                .handle(Observation {
                    path: Path::new("/sys/devices/usb/0"),
                    ..seen(Add, Some(Category::Usb), Signal::None)
                })
                .is_none()
        );
    }

    #[test]
    fn rejected_history_is_bounded_and_refreshes_recent_paths() {
        let mut tracker = full_active_cache();
        let paths: Vec<_> = (0..=RECENT_REJECTED)
            .map(|index| PathBuf::from(format!("/sys/devices/pci/{index}")))
            .collect();
        let pci = |index: usize| Observation {
            path: &paths[index],
            ..seen(Add, Some(Category::Pci), Signal::None)
        };
        for index in 0..RECENT_REJECTED {
            assert!(tracker.handle(pci(index)).is_some());
        }
        assert!(tracker.handle(pci(0)).is_none());
        assert!(tracker.handle(pci(RECENT_REJECTED)).is_some());
        assert_eq!(tracker.rejected.len(), RECENT_REJECTED);
        assert_eq!(tracker.recent.len(), RECENT_DEVICES);
        assert!(tracker.handle(pci(0)).is_none());
        assert!(tracker.handle(pci(1)).is_some());
    }

    #[test]
    fn full_cache_does_not_evict_active_devices_for_tombstones() {
        let mut tracker = Tracker::default();
        tracker.seed(seen(
            Add,
            Some(Category::Rfkill),
            Signal::Radio(RadioState::Unblocked),
        ));
        for index in 1..RECENT_DEVICES {
            let path = PathBuf::from(format!("/sys/devices/usb/{index}"));
            let mut usb = seen(Add, Some(Category::Usb), Signal::None);
            usb.path = &path;
            tracker.seed(usb);
        }
        let untracked = |action, category| Observation {
            path: Path::new("/sys/devices/usb/untracked"),
            ..seen(action, category, Signal::None)
        };
        let remove = || untracked(Remove, Some(Category::Usb));
        assert_eq!(tracker.handle(remove()).unwrap().kind.id(), "usb.removed");
        assert!(tracker.handle(remove()).is_none());
        assert_eq!(tracker.recent.len(), RECENT_DEVICES);
        assert_eq!(
            tracker
                .handle(seen(
                    Change,
                    Some(Category::Rfkill),
                    Signal::Radio(RadioState::HardwareBlocked)
                ))
                .map(|event| event.kind.id()),
            Some("hardware.rfkill_changed")
        );

        // A tombstone from a tracked device still suppresses duplicates until
        // its slot is needed by another active device.
        let tracked = || Observation {
            path: Path::new("/sys/devices/usb/1"),
            ..seen(Remove, Some(Category::Usb), Signal::None)
        };
        assert_eq!(tracker.handle(tracked()).unwrap().kind.id(), "usb.removed");
        assert!(tracker.handle(tracked()).is_none());

        let mut add = seen(Add, Some(Category::Usb), Signal::None);
        add.path = Path::new("/sys/devices/usb/new");
        assert_eq!(tracker.handle(add).unwrap().kind.id(), "usb.added");
        let mut retained = seen(Add, Some(Category::Usb), Signal::None);
        retained.path = Path::new("/sys/devices/usb/2");
        assert!(tracker.handle(retained).is_none());

        assert_eq!(
            tracker
                .handle(untracked(Add, Some(Category::Disk)))
                .unwrap()
                .kind
                .id(),
            "storage.added"
        );
        assert_eq!(
            tracker.handle(untracked(Remove, None)).unwrap().kind.id(),
            "storage.removed"
        );
        assert!(tracker.handle(remove()).is_none());
    }

    #[test]
    fn rfkill_distinguishes_hardware_and_software_without_reporting_device_nodes() {
        assert_eq!(
            radio_state(Some(true), Some(true)),
            Some(RadioState::HardwareBlocked)
        );
        let mut tracker = Tracker::default();
        let radio = |action, state| seen(action, Some(Category::Rfkill), Signal::Radio(state));
        assert!(tracker.handle(radio(Add, RadioState::Unblocked)).is_none());
        assert!(
            tracker
                .handle(radio(Change, RadioState::Unblocked))
                .is_none()
        );
        let switched = tracker
            .handle(radio(Change, RadioState::HardwareBlocked))
            .unwrap();
        assert_eq!(switched.kind.id(), "hardware.rfkill_changed");
        assert_eq!(switched.body, "example0: Blocked by hardware switch");
        assert!(
            tracker
                .handle(radio(Change, RadioState::HardwareBlocked))
                .is_none()
        );
        assert_eq!(
            tracker
                .handle(radio(Change, RadioState::SoftwareBlocked))
                .unwrap()
                .body,
            "example0: Blocked by software"
        );
        assert!(
            tracker
                .handle(seen(Remove, Some(Category::Rfkill), Signal::None))
                .is_none()
        );
    }

    #[test]
    fn state_cache_stays_bounded() {
        let mut tracker = Tracker::default();
        let disk_path = Path::new("/sys/devices/usb3/3-1/block/sdb");
        let mut disk = seen(Add, Some(Category::Disk), Signal::None);
        disk.path = disk_path;
        disk.label = Some("Existing drive".to_owned());
        tracker.seed(disk);
        for index in 0..RECENT_DEVICES + 5 {
            let path = PathBuf::from(format!("/sys/devices/{index}"));
            let mut pci = seen(Add, Some(Category::Pci), Signal::None);
            pci.path = &path;
            tracker.seed(pci);
        }
        assert_eq!(tracker.recent.len(), RECENT_DEVICES);
        let mut remove = seen(Remove, Some(Category::Disk), Signal::None);
        remove.path = disk_path;
        assert!(
            tracker
                .handle(remove)
                .unwrap()
                .body
                .contains("Existing drive")
        );

        let mut tracker = Tracker::default();
        for index in 0..RECENT_DEVICES + 5 {
            let path = PathBuf::from(format!("/sys/devices/{index}"));
            let mut add = seen(Add, Some(Category::Pci), Signal::None);
            add.path = &path;
            assert_eq!(tracker.handle(add).unwrap().kind.id(), "hardware.pci_added");
        }
        assert_eq!(tracker.recent.len(), RECENT_DEVICES);
        let mut oldest = seen(Remove, Some(Category::Pci), Signal::None);
        oldest.path = Path::new("/sys/devices/0");
        assert_eq!(
            tracker.handle(oldest).unwrap().kind.id(),
            "hardware.pci_removed"
        );
        assert_eq!(tracker.recent.len(), RECENT_DEVICES);
    }
}
