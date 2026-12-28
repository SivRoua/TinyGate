//! Local LAN management state and read-only JSON views.
//!
//! The gateway advertises a small HTTP API over mDNS once the Wi-Fi station
//! has an IP. This module keeps the snapshot consumed by that API: gateway
//! identity, network state, Zigbee readiness and the latest dynamic property
//! values observed on the bus.
use crate::gateway::command::Command;
use crate::gateway::model::{BRIGHTNESS, DeviceId, GatewayEvent, HUMIDITY, ILLUMINANCE, POWER, Property, TEMPERATURE, Value};
use serde::Serialize;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

pub const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_HTTP_PORT: u16 = 8080;
pub const FIRMWARE_VERSION: &str = "0.1.0";

#[derive(Debug)]
pub enum LanCommandError {
    InvalidArgument,
    UnsupportedAction,
}

pub fn parse_lan_command(body: &[u8]) -> Result<(Command, u64), LanCommandError> {
    let value: Json = serde_json::from_slice(body).map_err(|_| LanCommandError::InvalidArgument)?;
    let object = value.as_object().ok_or(LanCommandError::InvalidArgument)?;
    let device_text = object
        .get("device_id")
        .and_then(Json::as_str)
        .ok_or(LanCommandError::InvalidArgument)?;
    let device = device_text
        .parse::<DeviceId>()
        .map_err(|_| LanCommandError::InvalidArgument)?;
    let endpoint = object
        .get("endpoint")
        .and_then(Json::as_u64)
        .and_then(|n| u8::try_from(n).ok())
        .ok_or(LanCommandError::InvalidArgument)?;
    let timeout = match object.get("timeout_ms") {
        None => 5000,
        Some(v) => v.as_u64().ok_or(LanCommandError::InvalidArgument)?,
    };
    if !(100..=30_000).contains(&timeout) || !(1..=240).contains(&endpoint) {
        return Err(LanCommandError::InvalidArgument);
    }
    let action = object
        .get("action")
        .and_then(Json::as_str)
        .ok_or(LanCommandError::InvalidArgument)?;
    let id = "lan-pending".to_owned();
    match action {
        "set_power" => {
            if matches!(device, DeviceId::Ble(_)) && endpoint != 2 {
                return Err(LanCommandError::InvalidArgument);
            }
            let on = object
                .get("power")
                .and_then(Json::as_bool)
                .ok_or(LanCommandError::InvalidArgument)?;
            Ok((Command::set_power(id, device, endpoint, on, None), timeout))
        }
        "set_brightness" => {
            if !matches!(device, DeviceId::Ble(_)) {
                return Err(LanCommandError::UnsupportedAction);
            }
            let level = object
                .get("brightness")
                .and_then(Json::as_u64)
                .and_then(|n| u8::try_from(n).ok())
                .filter(|n| *n <= 100)
                .ok_or(LanCommandError::InvalidArgument)?;
            if endpoint != 1 {
                return Err(LanCommandError::InvalidArgument);
            }
            Ok((
                Command::set_brightness(id, device, endpoint, level, None),
                timeout,
            ))
        }
        _ => Err(LanCommandError::UnsupportedAction),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum SnapshotValue {
    Bool(bool),
    Number(f64),
    Text(String),
}

impl From<Value> for SnapshotValue {
    fn from(value: Value) -> Self {
        match value {
            Value::Bool(on) => Self::Bool(on),
            Value::Number(number) if number.is_finite() => Self::Number((f64::from(number) * 100.0).round() / 100.0),
            Value::Number(_) => Self::Text("NaN".to_string()),
            Value::Text(text) => Self::Text(text.to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PropertySnapshot {
    pub value: SnapshotValue,
    pub unit: &'static str,
    pub label: &'static str,
    pub display_unit: &'static str,
}

impl From<(Property, Value)> for PropertySnapshot {
    fn from((property, value): (Property, Value)) -> Self {
        Self {
            value: value.into(),
            unit: property.unit,
            label: property.label,
            display_unit: property.display_unit,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct EndpointSnapshot {
    pub properties: BTreeMap<String, PropertySnapshot>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeviceSnapshot {
    pub device_id: String,
    pub online: bool,
    pub endpoints: BTreeMap<String, EndpointSnapshot>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GatewayInfo {
    // identity captured at boot for management, mDNS and cloud uplink
    pub gateway_id: String,
    pub hostname: String,
    pub instance_name: String,
    pub boot_id: String,
    pub boot_counter: u32,
    pub port: u16,
}

#[derive(Clone, Debug)]
pub struct ManagementState {
    info: GatewayInfo,
    ip: Option<[u8; 4]>,
    wifi_connected: bool,
    zigbee_ready: bool,
    mqtt_connected: bool,
    power_state: &'static str,
    soc_temp_c: Option<f32>,
    free_heap_bytes: Option<u32>,
    devices: BTreeMap<String, DeviceSnapshot>,
}

impl ManagementState {
    pub fn new(info: GatewayInfo) -> Self {
        Self {
            info,
            ip: None,
            wifi_connected: false,
            zigbee_ready: false,
            mqtt_connected: false,
            power_state: "unavailable",
            soc_temp_c: None,
            free_heap_bytes: None,
            devices: BTreeMap::new(),
        }
    }

    pub fn info(&self) -> &GatewayInfo {
        &self.info
    }

    pub fn ip(&self) -> Option<[u8; 4]> {
        self.ip
    }

    pub fn set_network(&mut self, has_ip: bool, ip: [u8; 4]) {
        self.wifi_connected = has_ip;
        self.ip = has_ip.then_some(ip);
    }

    pub fn set_mqtt_connected(&mut self, connected: bool) {
        self.mqtt_connected = connected;
    }

    pub fn set_power_state(&mut self, state: &'static str) {
        self.power_state = state;
    }

    pub fn set_board_health(&mut self, soc_temp_c: Option<f32>, free_heap_bytes: Option<u32>) {
        self.soc_temp_c = soc_temp_c;
        self.free_heap_bytes = free_heap_bytes;
    }

    pub fn apply_event(&mut self, event: GatewayEvent) {
        match event {
            GatewayEvent::RadioZigbee { ready } => self.zigbee_ready = ready,
            GatewayEvent::PeerPresence { device, online, .. } => {
                let device_id = device.to_string();
                let entry =
                    self.devices
                        .entry(device_id.clone())
                        .or_insert_with(|| DeviceSnapshot {
                            device_id,
                            online,
                            endpoints: BTreeMap::new(),
                        });
                entry.online = online;
            }
            GatewayEvent::Property {
                device,
                endpoint,
                property,
                value,
            } => {
                let device_id = device.to_string();
                let entry =
                    self.devices
                        .entry(device_id.clone())
                        .or_insert_with(|| DeviceSnapshot {
                            device_id,
                            online: true,
                            endpoints: BTreeMap::new(),
                        });
                entry.online = true;
                entry
                    .endpoints
                    .entry(endpoint.to_string())
                    .or_default()
                    .properties
                    .insert(property.name().to_string(), (property, value).into());
            }
        }
    }

    /// Build fresh live `PeerPresence` + `Property` events representing every
    /// device currently known to the gateway, used to resync cloud state on
    /// MQTT (re)connect after offline spooling.
    pub fn live_snapshot_events(&self) -> Vec<GatewayEvent> {
        let mut events = Vec::new();
        for device in self.devices.values() {
            let Ok(device_id) = device.device_id.parse::<DeviceId>() else {
                continue;
            };
            events.push(GatewayEvent::PeerPresence {
                device: device_id,
                address: 0,
                online: device.online,
            });
            if !device.online {
                continue;
            }
            for (ep_str, ep) in &device.endpoints {
                let Ok(endpoint) = ep_str.parse::<u8>() else {
                    continue;
                };
                for (prop_name, snap) in &ep.properties {
                    let Some(property) = property_by_name(prop_name) else {
                        continue;
                    };
                    let Some(value) = json_to_value(&snap.value) else {
                        continue;
                    };
                    events.push(GatewayEvent::Property {
                        device: device_id,
                        endpoint,
                        property,
                        value,
                    });
                }
            }
        }
        events
    }

    pub fn info_json(&self) -> Json {
        json!({
            "schema_version": SCHEMA_VERSION,
            "gateway_id": self.info.gateway_id,
            "hostname": self.info.hostname,
            "instance_name": self.info.instance_name,
            "firmware": FIRMWARE_VERSION,
            "boot_id": self.info.boot_id,
            "boot_counter": self.info.boot_counter,
            "wifi_connected": self.wifi_connected,
            "ip": self.ip.map(ipv4_string),
            "port": self.info.port,
            "zigbee_ready": self.zigbee_ready,
            "mqtt_connected": self.mqtt_connected,
            "power_state": self.power_state,
            "soc_temp_c": self.soc_temp_c.map(|t| (f64::from(t) * 10.0).round() / 10.0),
            "free_heap_bytes": self.free_heap_bytes,
            "device_count": self.devices.len(),
        })
    }

    pub fn devices_json(&self) -> Json {
        let devices: Vec<&DeviceSnapshot> = self.devices.values().collect();
        json!({
            "schema_version": SCHEMA_VERSION,
            "gateway_id": self.info.gateway_id,
            "devices": devices,
        })
    }
}

pub fn ipv4_string(ip: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

static STATE: Mutex<Option<ManagementState>> = Mutex::new(None);

fn state_lock() -> MutexGuard<'static, Option<ManagementState>> {
    STATE.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub fn init_state(info: GatewayInfo) {
    *state_lock() = Some(ManagementState::new(info));
}

pub fn update(change: impl FnOnce(&mut ManagementState)) {
    if let Some(state) = state_lock().as_mut() {
        change(state);
    }
}

pub fn with_state<R>(read: impl FnOnce(&ManagementState) -> R) -> Option<R> {
    state_lock().as_ref().map(read)
}

pub fn info_json() -> Option<Json> {
    with_state(ManagementState::info_json)
}

pub fn devices_json() -> Option<Json> {
    with_state(ManagementState::devices_json)
}

pub fn ip() -> Option<[u8; 4]> {
    with_state(ManagementState::ip).flatten()
}

pub fn live_snapshot_events() -> Vec<GatewayEvent> {
    STATE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .as_ref()
        .map(ManagementState::live_snapshot_events)
        .unwrap_or_default()
}

fn property_by_name(name: &str) -> Option<Property> {
    match name {
        "temperature" => Some(TEMPERATURE),
        "humidity" => Some(HUMIDITY),
        "illuminance" => Some(ILLUMINANCE),
        "power" => Some(POWER),
        "brightness" => Some(BRIGHTNESS),
        _ => None,
    }
}

fn json_to_value(value: &SnapshotValue) -> Option<Value> {
    match value {
        SnapshotValue::Bool(on) => Some(Value::Bool(*on)),
        SnapshotValue::Number(num) => Some(Value::Number(*num as f32)),
        SnapshotValue::Text(_) => None,
    }
}

pub fn gateway_id() -> Option<String> {
    with_state(|state| state.info.gateway_id.clone())
}

/// Boot identity used by the MQTT uplink thread.
pub fn info_snapshot() -> Option<GatewayInfo> {
    with_state(|state| state.info.clone())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChunkedBody {
    Complete(Vec<u8>),
    Incomplete,
    Invalid,
}

/// Decode an HTTP/1.1 `Transfer-Encoding: chunked` body (bounded by the caller).
pub fn decode_chunked_body(raw: &[u8]) -> ChunkedBody {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let Some(rel_crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return ChunkedBody::Incomplete;
        };
        let line = &raw[pos..pos + rel_crlf];
        let Ok(text) = std::str::from_utf8(line) else {
            return ChunkedBody::Invalid;
        };
        let size_hex = text.split(";").next().unwrap_or("").trim();
        if size_hex.is_empty() {
            return ChunkedBody::Invalid;
        }
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            return ChunkedBody::Invalid;
        };
        pos += rel_crlf + 2;
        if size == 0 {
            if raw[pos..].starts_with(b"\r\n") {
                return ChunkedBody::Complete(out);
            }
            if raw[pos..].windows(4).any(|w| w == b"\r\n\r\n") {
                return ChunkedBody::Complete(out);
            }
            return ChunkedBody::Incomplete;
        }
        let Some(data_end) = pos.checked_add(size) else {
            return ChunkedBody::Invalid;
        };
        if raw.len() < data_end + 2 {
            return ChunkedBody::Incomplete;
        }
        if &raw[data_end..data_end + 2] != b"\r\n" {
            return ChunkedBody::Invalid;
        }
        out.extend_from_slice(&raw[pos..data_end]);
        pos = data_end + 2;
    }
}
