// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

pub type Tx = tokio::sync::mpsc::Sender<Event>;

macro_rules! event_kinds {
    ($($kind:ident => $id:literal),+ $(,)?) => {
        #[derive(Clone, Copy)]
        pub enum EventKind {
            $($kind),+
        }

        impl EventKind {
            pub const fn id(self) -> &'static str {
                match self {
                    $(Self::$kind => $id),+
                }
            }

            pub fn is_known(id: &str) -> bool {
                matches!(id, $($id)|+)
            }
        }
    };
}

event_kinds! {
    UsbAdded => "usb.added",
    UsbRemoved => "usb.removed",
    UsbChanged => "usb.changed",
    StorageAdded => "storage.added",
    StorageRemoved => "storage.removed",
    StorageMediaChanged => "storage.media_changed",
    HardwareJoystickAdded => "hardware.joystick_added",
    HardwareJoystickRemoved => "hardware.joystick_removed",
    HardwareBluetoothAdded => "hardware.bluetooth_added",
    HardwareBluetoothRemoved => "hardware.bluetooth_removed",
    HardwarePciAdded => "hardware.pci_added",
    HardwarePciRemoved => "hardware.pci_removed",
    HardwareRfkillChanged => "hardware.rfkill_changed",
    NetworkConnectivity => "network.connectivity",
    NetworkDeviceActivated => "network.device.activated",
    NetworkDeviceFailed => "network.device.failed",
    NetworkEthernetCarrierUp => "network.ethernet.carrier_up",
    NetworkEthernetCarrierDown => "network.ethernet.carrier_down",
    NetworkWifiAssociated => "network.wifi.associated",
    NetworkWifiDisassociated => "network.wifi.disassociated",
    NetworkDhcpAcquired => "network.dhcp.acquired",
    NetworkDhcpChanged => "network.dhcp.changed",
    NetworkDhcpLost => "network.dhcp.lost",
    NetworkIpAssigned => "network.ip.assigned",
    NetworkIpLost => "network.ip.lost",
    BluetoothAdapterAdded => "bluetooth.adapter.added",
    BluetoothAdapterRemoved => "bluetooth.adapter.removed",
    BluetoothAdapterPoweredOn => "bluetooth.adapter.powered_on",
    BluetoothAdapterPoweredOff => "bluetooth.adapter.powered_off",
    BluetoothConnected => "bluetooth.connected",
    BluetoothDisconnected => "bluetooth.disconnected",
    BluetoothPaired => "bluetooth.paired",
    BluetoothUnpaired => "bluetooth.unpaired",
    BluetoothDeviceRemoved => "bluetooth.device.removed",
    BluetoothError => "bluetooth.error",
    PowerExternalConnected => "power.external_connected",
    PowerExternalDisconnected => "power.external_disconnected",
    BatteryLow => "battery.low",
    BatteryCritical => "battery.critical",
    BatteryEmpty => "battery.empty",
    BatteryFull => "battery.full",
    SyschimeTest => "syschime.test",
}

pub struct Event {
    pub kind: EventKind,
    pub title: String,
    pub body: String,
    pub urgent: bool,
}

impl Event {
    pub fn new(kind: EventKind, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            body: body.into(),
            urgent: false,
        }
    }

    pub fn critical(mut self) -> Self {
        self.urgent = true;
        self
    }
}
