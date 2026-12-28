//! Provisioning service: BLE peripheral + Wi-Fi onboarding + terminal control.
//!
//! Owns the `tg_ble` host and the `tg_wifi` station while provisioning runs.
//! Writes arrive through the C provisioning queue; this task applies them and
//! publishes status on the BLE status characteristic. When the station gets an
//! IP the QR view is dismissed and the panel returns to the status page.
use crate::drivers::radio::{ble_provision as ble, coex, connectivity, wifi};
use crate::drivers::sys::{ClockSync, unix_seconds};
use crate::gateway::ble_command::{BleAction, BleCommandRunner, LinkState};
use crate::gateway::ble_scan::{self, ScanCollector, ScannedDevice, TerminalCommand, TerminalRole};
use crate::gateway::command::Store;
use crate::gateway::model::{BRIGHTNESS, DeviceId, GatewayEvent, POWER, Value};
use crate::gateway::settings::{BleBinding, BleStore};
use crate::gateway::wifi_keepalive::{
    Action as WifiAction, LinkSnapshot, WifiKeepalive, next_backoff,
};
use crate::gateway::{bus, command};
use embassy_time::{Duration, Instant, Timer};
use log::{debug, info, warn};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const ZIGBEE_SETTLE_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const BRIGHTNESS_CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
const BLE_RETRY_MIN: Duration = Duration::from_secs(10);
const BLE_RETRY_MAX: Duration = Duration::from_secs(60);
const MAX_SCAN_EVENTS_PER_TICK: usize = 16;
const MAX_GATT_EVENTS_PER_TICK: usize = 16;

struct PendingConnect {
    address: String,
    name: String,
    address_le: [u8; 6],
    address_type: u8,
    role: TerminalRole,
    device: Option<DeviceId>,
    deadline: Instant,
}

fn ble_device_id(address_le: [u8; 6]) -> Option<DeviceId> {
    let mut display = address_le;
    display.reverse();
    DeviceId::from_ble(display)
}

fn publish_presence(device: DeviceId, online: bool) {
    bus::publish(GatewayEvent::PeerPresence {
        device,
        address: 0,
        online,
    });
}

fn publish_brightness(device: DeviceId, value: u8) {
    bus::publish(GatewayEvent::Property {
        device,
        endpoint: 1,
        property: BRIGHTNESS,
        value: Value::Number(f32::from(value)),
    });
}

fn publish_power(device: DeviceId, on: bool) {
    bus::publish(GatewayEvent::Property {
        device,
        endpoint: 2,
        property: POWER,
        value: Value::Bool(on),
    });
}

fn link_snapshot(status: &wifi::WifiStatus) -> LinkSnapshot {
    LinkSnapshot {
        initialized: status.initialized,
        scanning: status.scanning,
        connecting: status.connecting,
        disconnecting: status.disconnecting,
        associated: status.associated,
        has_ip: status.has_ip,
        disconnect_reason: status.disconnect_reason,
    }
}

fn step_wifi_keepalive(
    keepalive: &mut WifiKeepalive,
    wifi_online: &mut bool,
    now: Instant,
) -> wifi::WifiStatus {
    let status = wifi::full_status();
    let snap = link_snapshot(&status);
    let (transition, action) = keepalive.poll(&snap, *wifi_online, now);
    *wifi_online = status.has_ip;

    if transition.lost_ip {
        warn!(
            "Wi-Fi uplink lost (associated={}, reason={}); keepalive scheduled reconnect",
            status.associated, status.disconnect_reason
        );
    }

    if transition.gained_ip {
        if let Some((ssid, password)) = keepalive.take_pending_save() {
            match wifi::save_credentials(&ssid, &password) {
                Ok(()) => info!(
                    "Wi-Fi credentials saved to flash (ssid {} bytes)",
                    ssid.len()
                ),
                Err(err) => warn!("Wi-Fi credentials save failed: {err:#}"),
            }
        }
        let text = format!(
            "{{\"state\":\"online\",\"ip\":\"{}.{}.{}.{}\"}}",
            status.ipv4[0], status.ipv4[1], status.ipv4[2], status.ipv4[3]
        );
        if keepalive.take_notify_online() {
            let _ = ble::prov_notify(&text);
        }
        bus::set_provisioning_active(false);
        info!("Wi-Fi uplink ready: {text}");
    }

    match action {
        WifiAction::Disconnect => match wifi::disconnect() {
            Ok(()) => {
                info!("Wi-Fi keepalive: reset stalled link/session before reconnect");
                keepalive.on_disconnect_submitted(now, true);
            }
            Err(err) => {
                warn!("Wi-Fi disconnect failed: {err:#}");
                keepalive.on_disconnect_submitted(now, false);
            }
        },
        WifiAction::Connect { ssid, password } => match wifi::connect(&ssid, &password) {
            Ok(()) => {
                info!(
                    "Wi-Fi connect requested (ssid {} bytes, reason={})",
                    ssid.len(),
                    status.disconnect_reason
                );
                keepalive.on_connect_submitted(now, true);
            }
            Err(err) => {
                warn!("Wi-Fi connect failed: {err:#}");
                keepalive.on_connect_submitted(now, false);
            }
        },
        WifiAction::None => {}
    }

    status
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlStep {
    Services(u32),
    Characteristics(u32),
    Descriptors(u32),
    Subscribe(u32),
    InitialRead(u32),
    SubscribePower(u32),
    InitialReadPower(u32),
    Ready,
    Unsupported,
}

struct TerminalControl {
    address: String,
    device: Option<DeviceId>,
    connection: u16,
    step: ControlStep,
    service_start: u16,
    service_end: u16,
    value_handle: u16,
    cccd_handle: u16,
    brightness: Option<u8>,
    power_value_handle: u16,
    power_cccd_handle: u16,
    power: Option<bool>,
    queued_value: Option<u8>,
    writing: Option<u8>,
    writing_power: Option<bool>,
    writing_owner: Option<WriteOwner>,
    write_request: Option<u32>,
    confirm_deadline: Option<Instant>,
    step_deadline: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteOwner {
    Phone,
    Journal,
}

impl TerminalControl {
    fn new(connection: u16, address: String, device: Option<DeviceId>) -> Self {
        Self {
            address,
            device,
            connection,
            step: ControlStep::Unsupported,
            service_start: 0,
            service_end: 0,
            value_handle: 0,
            cccd_handle: 0,
            brightness: None,
            power_value_handle: 0,
            power_cccd_handle: 0,
            power: None,
            queued_value: None,
            writing: None,
            writing_power: None,
            writing_owner: None,
            write_request: None,
            confirm_deadline: None,
            step_deadline: Instant::now() + DISCOVERY_TIMEOUT,
        }
    }
}

fn next_gatt_id(next_id: &mut u32) -> u32 {
    *next_id = next_id.wrapping_add(1);
    if *next_id == 0 {
        *next_id = 1;
    }
    *next_id
}

fn brightness_failed(address: &str, value: Option<u8>, reason: &str) {
    let _ = ble::prov_notify(&ble_scan::brightness_json(
        "failed",
        address,
        value,
        Some(reason),
    ));
}

fn fail_control(control: &mut TerminalControl, reason: &str) {
    if control.step == ControlStep::Unsupported {
        return;
    }
    warn!(
        "BLE terminal control unavailable: {} reason={reason}",
        control.address
    );
    control.step = ControlStep::Unsupported;
    control.queued_value = None;
    control.writing = None;
    control.writing_power = None;
    control.write_request = None;
    control.confirm_deadline = None;
    brightness_failed(&control.address, None, reason);
}

fn begin_discovery(
    connection: u16,
    address: String,
    device: Option<DeviceId>,
    next_id: &mut u32,
) -> TerminalControl {
    let mut control = TerminalControl::new(connection, address, device);
    let request = next_gatt_id(next_id);
    match ble::services(connection, request) {
        Ok(()) => {
            control.step = ControlStep::Services(request);
            control.step_deadline = Instant::now() + DISCOVERY_TIMEOUT;
            info!(
                "BLE terminal discovery started: {} conn={connection}",
                control.address
            );
        }
        Err(err) => {
            warn!("BLE service discovery submit: {err:#}");
            fail_control(&mut control, "discover");
        }
    }
    control
}

fn pump_brightness(control: &mut TerminalControl, next_id: &mut u32) {
    if control.step != ControlStep::Ready || control.writing.is_some() || control.writing_power.is_some() {
        return;
    }
    let Some(value) = control.queued_value.take() else {
        return;
    };
    if control.value_handle == 0 {
        brightness_failed(&control.address, Some(value), "write");
        return;
    }
    let request = next_gatt_id(next_id);
    match ble::write(control.connection, control.value_handle, &[value], request) {
        Ok(()) => {
            control.writing = Some(value);
            control.writing_owner = Some(WriteOwner::Phone);
            control.write_request = Some(request);
            control.confirm_deadline = None;
            info!(
                "BLE brightness write sent: {} value={value} req={request}",
                control.address
            );
        }
        Err(err) => {
            warn!("BLE brightness write submit: {err:#}");
            brightness_failed(&control.address, Some(value), "write");
        }
    }
}

fn fail_write(control: &mut TerminalControl, next_id: &mut u32, reason: &str) {
    let value = control.writing.take();
    control.write_request = None;
    control.confirm_deadline = None;
    if let Some(value) = value {
        warn!(
            "BLE brightness failed: {} value={value} reason={reason}",
            control.address
        );
        brightness_failed(&control.address, Some(value), reason);
    }
    pump_brightness(control, next_id);
}

fn handle_control_gatt(
    event: ble::GattEvent,
    active: &mut Option<TerminalControl>,
    next_id: &mut u32,
    runner: &mut BleCommandRunner,
    store: &mut impl Store,
) {
    let Some(control) = active.as_mut() else {
        return;
    };
    match event {
        ble::GattEvent::Service {
            connection,
            start,
            end,
            uuid,
            request_id,
        } => {
            if connection != control.connection {
                return;
            }
            if let ControlStep::Services(request) = control.step
                && request == request_id
                && uuid.eq_ignore_ascii_case(ble_scan::CONTROLLER_SERVICE_UUID)
            {
                control.service_start = start;
                control.service_end = end;
                info!(
                    "BLE controller service found: {} handles {start}..={end}",
                    control.address
                );
            }
        }
        ble::GattEvent::Characteristic {
            connection,
            handle,
            uuid,
            request_id,
            ..
        } => {
            if connection != control.connection {
                return;
            }
            if let ControlStep::Characteristics(request) = control.step
                && request == request_id
            {
                if uuid.eq_ignore_ascii_case(ble_scan::BRIGHTNESS_CHAR_UUID) {
                    control.value_handle = handle;
                    info!(
                        "BLE brightness characteristic found: {} handle={handle}",
                        control.address
                    );
                } else if uuid.eq_ignore_ascii_case(ble_scan::BUZZER_CHAR_UUID) {
                    control.power_value_handle = handle;
                    info!(
                        "BLE buzzer characteristic found: {} handle={handle}",
                        control.address
                    );
                }
            }
        }
        ble::GattEvent::Descriptor {
            connection,
            handle,
            uuid,
            request_id,
        } => {
            if connection != control.connection {
                return;
            }
            if let ControlStep::Descriptors(request) = control.step
                && request == request_id
                && uuid.eq_ignore_ascii_case(ble_scan::CCCD_UUID)
            {
                let belongs_to_power = control.power_value_handle != 0
                    && if control.power_value_handle > control.value_handle {
                        handle > control.power_value_handle
                    } else {
                        handle > control.power_value_handle && handle < control.value_handle
                    };
                if belongs_to_power {
                    control.power_cccd_handle = handle;
                } else if control.cccd_handle == 0 {
                    control.cccd_handle = handle;
                }
            }
        }
        ble::GattEvent::Value {
            connection,
            handle,
            data,
            request_id,
            status,
        } => {
            if connection != control.connection {
                return;
            }
            if let ControlStep::InitialRead(request) = control.step
                && request == request_id
                && handle == control.value_handle
                && status == 0
                && let Some(value) = ble_scan::parse_brightness_value(&data)
            {
                control.brightness = Some(value);
                info!("BLE brightness reported: {} value={value}", control.address);
                if let Some(device) = control.device {
                    publish_brightness(device, value);
                }
                let text =
                    ble_scan::brightness_json("reported", &control.address, Some(value), None);
                let _ = ble::prov_notify(&text);
            } else if let ControlStep::InitialReadPower(request) = control.step
                && request == request_id
                && handle == control.power_value_handle
                && status == 0
                && let Some(on) = ble_scan::parse_power_value(&data)
            {
                control.power = Some(on);
                info!(
                    "BLE buzzer reported: {} state={}",
                    control.address,
                    if on { "ON" } else { "OFF" }
                );
                if let Some(device) = control.device {
                    publish_power(device, on);
                }
            }
        }
        ble::GattEvent::OperationDone {
            connection,
            request_id,
            status,
        } => {
            if connection != control.connection {
                return;
            }
            if control.write_request == Some(request_id) {
                control.write_request = None;
                if control.writing_owner == Some(WriteOwner::Journal) {
                    runner.on_write_ack(Instant::now(), status, store);
                    if status == 0 {
                        control.confirm_deadline = Some(Instant::now() + Duration::from_secs(5));
                    } else {
                        control.writing = None;
                        control.writing_power = None;
                        control.writing_owner = None;
                    }
                } else if status == 0 {
                    control.confirm_deadline = Some(Instant::now() + BRIGHTNESS_CONFIRM_TIMEOUT);
                } else {
                    fail_write(control, next_id, "write");
                }
                return;
            }
            let step = control.step;
            match step {
                ControlStep::Services(request) if request == request_id => {
                    if status == 0 && control.service_start != 0 && control.service_end != 0 {
                        let next = next_gatt_id(next_id);
                        match ble::characteristics(
                            control.connection,
                            control.service_start,
                            control.service_end,
                            next,
                        ) {
                            Ok(()) => {
                                control.step = ControlStep::Characteristics(next);
                                control.step_deadline = Instant::now() + DISCOVERY_TIMEOUT;
                            }
                            Err(err) => {
                                warn!("BLE characteristic discovery submit: {err:#}");
                                fail_control(control, "discover");
                            }
                        }
                    } else {
                        fail_control(control, "unsupported");
                    }
                }
                ControlStep::Characteristics(request) if request == request_id => {
                    if status == 0
                        && control.value_handle != 0
                        && control.value_handle < control.service_end
                    {
                        let next = next_gatt_id(next_id);
                        let start_handle = if control.power_value_handle != 0 {
                            control.value_handle.min(control.power_value_handle)
                        } else {
                            control.value_handle
                        };
                        match ble::descriptors(
                            control.connection,
                            start_handle,
                            control.service_end,
                            next,
                        ) {
                            Ok(()) => {
                                control.step = ControlStep::Descriptors(next);
                                control.step_deadline = Instant::now() + DISCOVERY_TIMEOUT;
                            }
                            Err(err) => {
                                warn!("BLE descriptor discovery submit: {err:#}");
                                fail_control(control, "discover");
                            }
                        }
                    } else {
                        fail_control(control, "unsupported");
                    }
                }
                ControlStep::Descriptors(request) if request == request_id => {
                    if status == 0 && control.cccd_handle != 0 {
                        let handle = control.cccd_handle;
                        let next = next_gatt_id(next_id);
                        match ble::subscribe(control.connection, handle, 2, next) {
                            Ok(()) => {
                                control.step = ControlStep::Subscribe(next);
                                control.step_deadline = Instant::now() + DISCOVERY_TIMEOUT;
                            }
                            Err(err) => {
                                warn!("BLE brightness subscribe submit: {err:#}");
                                fail_control(control, "subscribe");
                            }
                        }
                    } else {
                        fail_control(control, "unsupported");
                    }
                }
                ControlStep::Subscribe(request) if request == request_id => {
                    if status == 0 {
                        let handle = control.value_handle;
                        let next = next_gatt_id(next_id);
                        match ble::read(control.connection, handle, next) {
                            Ok(()) => {
                                control.step = ControlStep::InitialRead(next);
                                control.step_deadline = Instant::now() + DISCOVERY_TIMEOUT;
                            }
                            Err(err) => {
                                warn!("BLE brightness read submit: {err:#}");
                                fail_control(control, "read");
                            }
                        }
                    } else {
                        fail_control(control, "subscribe");
                    }
                }
                ControlStep::InitialRead(request) if request == request_id => {
                    if status == 0 {
                        if control.power_value_handle != 0 && control.power_cccd_handle != 0 {
                            let handle = control.power_cccd_handle;
                            let next = next_gatt_id(next_id);
                            match ble::subscribe(control.connection, handle, 2, next) {
                                Ok(()) => {
                                    control.step = ControlStep::SubscribePower(next);
                                    control.step_deadline = Instant::now() + DISCOVERY_TIMEOUT;
                                    return;
                                }
                                Err(err) => {
                                    warn!("BLE buzzer subscribe submit (continuing brightness-only): {err:#}");
                                    control.power_value_handle = 0;
                                    control.power_cccd_handle = 0;
                                }
                            }
                        }
                        control.step = ControlStep::Ready;
                        info!(
                            "BLE terminal control ready: {} brightness={:?} buzzer={:?}",
                            control.address, control.brightness, control.power
                        );
                        if control.brightness.is_none() {
                            brightness_failed(&control.address, None, "read");
                        }
                        pump_brightness(control, next_id);
                    } else {
                        fail_control(control, "read");
                    }
                }
                ControlStep::SubscribePower(request) if request == request_id => {
                    if status == 0 {
                        let handle = control.power_value_handle;
                        let next = next_gatt_id(next_id);
                        match ble::read(control.connection, handle, next) {
                            Ok(()) => {
                                control.step = ControlStep::InitialReadPower(next);
                                control.step_deadline = Instant::now() + DISCOVERY_TIMEOUT;
                            }
                            Err(err) => {
                                warn!("BLE buzzer read submit (continuing brightness-only): {err:#}");
                                control.power_value_handle = 0;
                                control.power_cccd_handle = 0;
                                control.step = ControlStep::Ready;
                                pump_brightness(control, next_id);
                            }
                        }
                    } else {
                        warn!("BLE buzzer subscribe failed (status={status}); continuing brightness-only");
                        control.power_value_handle = 0;
                        control.power_cccd_handle = 0;
                        control.step = ControlStep::Ready;
                        pump_brightness(control, next_id);
                    }
                }
                ControlStep::InitialReadPower(request) if request == request_id => {
                    if status != 0 {
                        warn!("BLE buzzer initial read failed (status={status})");
                    }
                    control.step = ControlStep::Ready;
                    info!(
                        "BLE terminal control ready: {} brightness={:?} buzzer={:?}",
                        control.address, control.brightness, control.power
                    );
                    if control.brightness.is_none() {
                        brightness_failed(&control.address, None, "read");
                    }
                    pump_brightness(control, next_id);
                }
                _ => {}
            }
        }
        ble::GattEvent::Notification {
            connection,
            handle,
            data,
        } => {
            if connection != control.connection {
                return;
            }
            if control.power_value_handle != 0 && handle == control.power_value_handle {
                let Some(on) = ble_scan::parse_power_value(&data) else {
                    warn!(
                        "BLE buzzer indication rejected: {} len={}",
                        control.address,
                        data.len()
                    );
                    return;
                };
                control.power = Some(on);
                info!(
                    "BLE buzzer indicated: {} state={}",
                    control.address,
                    if on { "ON" } else { "OFF" }
                );
                if control.writing_owner == Some(WriteOwner::Journal) {
                    runner.on_power_indicated(on, store);
                    if control.writing_power == Some(on) {
                        control.writing_power = None;
                        control.writing_owner = None;
                        control.write_request = None;
                        control.confirm_deadline = None;
                    }
                    if let Some(device) = control.device {
                        publish_power(device, on);
                    }
                    if control.writing.is_none() && control.writing_power.is_none() {
                        pump_brightness(control, next_id);
                    }
                } else if let Some(device) = control.device {
                    publish_power(device, on);
                }
                return;
            }
            if control.value_handle == 0 || handle != control.value_handle {
                return;
            }
            let Some(value) = ble_scan::parse_brightness_value(&data) else {
                warn!(
                    "BLE brightness indication rejected: {} len={}",
                    control.address,
                    data.len()
                );
                return;
            };
            control.brightness = Some(value);
            if control.writing_owner == Some(WriteOwner::Journal) {
                runner.on_indicated(value, store);
                if control.writing == Some(value) {
                    control.writing = None;
                    control.writing_owner = None;
                    control.write_request = None;
                    control.confirm_deadline = None;
                }
                if let Some(device) = control.device {
                    publish_brightness(device, value);
                }
                let _ = ble::prov_notify(&ble_scan::brightness_json(
                    "reported",
                    &control.address,
                    Some(value),
                    None,
                ));
                if control.writing.is_none() {
                    pump_brightness(control, next_id);
                }
            } else if control.writing == Some(value) {
                control.writing = None;
                control.writing_owner = None;
                control.write_request = None;
                control.confirm_deadline = None;
                info!("BLE brightness applied: {} value={value}", control.address);
                if let Some(device) = control.device {
                    publish_brightness(device, value);
                }
                let text =
                    ble_scan::brightness_json("applied", &control.address, Some(value), None);
                let _ = ble::prov_notify(&text);
                pump_brightness(control, next_id);
            } else if control.writing.is_none() {
                info!(
                    "BLE brightness reported (indication): {} value={value}",
                    control.address
                );
                if let Some(device) = control.device {
                    publish_brightness(device, value);
                }
                let text =
                    ble_scan::brightness_json("reported", &control.address, Some(value), None);
                let _ = ble::prov_notify(&text);
            }
        }
        _ => {}
    }
}

fn check_control_timeouts(
    active: &mut Option<TerminalControl>,
    next_id: &mut u32,
    runner: &mut BleCommandRunner,
    store: &mut impl Store,
) {
    let Some(control) = active.as_mut() else {
        return;
    };
    if control
        .confirm_deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        match control.writing_owner {
            Some(WriteOwner::Journal) => {
                runner.on_tick(Instant::now(), store, LinkState::default());
                if !runner.is_owning_write_lane() {
                    control.writing = None;
                    control.writing_power = None;
                    control.writing_owner = None;
                    control.write_request = None;
                    control.confirm_deadline = None;
                    pump_brightness(control, next_id);
                }
            }
            Some(WriteOwner::Phone) => fail_write(control, next_id, "confirm"),
            None => control.confirm_deadline = None,
        }
        return;
    }
    if !matches!(control.step, ControlStep::Ready | ControlStep::Unsupported)
        && Instant::now() >= control.step_deadline
    {
        fail_control(control, "discover");
    }
}

fn handle_terminal(
    data: &str,
    scan: &mut Option<ScanCollector>,
    pending_connect: &mut Option<PendingConnect>,
    active: &mut Option<TerminalControl>,
    next_id: &mut u32,
    last_scan_devices: &[ScannedDevice],
    journal_busy: bool,
) {
    info!("BLE provisioning: terminal write received");
    match ble_scan::parse_control(data) {
        Some(TerminalCommand::Scan) => start_scan(scan, pending_connect),
        Some(TerminalCommand::Brightness { address, value }) => {
            let display = ble_scan::display_address(address);
            if journal_busy {
                brightness_failed(&display, Some(value), "busy");
                return;
            }
            let Some(control) = active.as_mut().filter(|control| control.address == display) else {
                warn!("BLE brightness rejected (not connected): {display} value={value}");
                brightness_failed(&display, Some(value), "not_connected");
                return;
            };
            match control.step {
                ControlStep::Ready => {
                    control.queued_value = Some(value);
                    info!(
                        "BLE brightness requested: {} value={value}",
                        control.address
                    );
                    pump_brightness(control, next_id);
                }
                ControlStep::Unsupported => {
                    brightness_failed(&control.address, Some(value), "unsupported");
                }
                _ => {
                    control.queued_value = Some(value);
                    info!(
                        "BLE brightness queued until discovery completes: {} value={value}",
                        control.address
                    );
                }
            }
        }
        Some(TerminalCommand::Connect {
            role,
            address,
            address_type,
        }) => {
            let display = ble_scan::display_address(address);
            info!(
                "BLE terminal connect requested: role={} address={display} type={}",
                role.as_str(),
                ble_scan::address_type_name(address_type)
            );
            if scan.is_some() || pending_connect.is_some() {
                let _ = ble::prov_notify(&ble_scan::terminal_json("failed", Some(&display), None));
                return;
            }
            if let Some(control) = active.as_ref() {
                if control.address == display {
                    info!(
                        "BLE terminal already connected: {display} (conn {})",
                        control.connection
                    );
                    let _ = ble::prov_notify(&ble_scan::terminal_json(
                        "connected",
                        Some(&display),
                        Some(control.connection),
                    ));
                    if let Some(value) = control.brightness
                        && control.step == ControlStep::Ready
                    {
                        let _ = ble::prov_notify(&ble_scan::brightness_json(
                            "reported",
                            &display,
                            Some(value),
                            None,
                        ));
                    }
                } else {
                    let _ =
                        ble::prov_notify(&ble_scan::terminal_json("failed", Some(&display), None));
                }
                return;
            }
            let Some(device) = ble_device_id(address) else {
                let _ = ble::prov_notify(&ble_scan::terminal_json("failed", Some(&display), None));
                return;
            };
            let scanned = last_scan_devices.iter().find(|scanned| {
                scanned.address == address && (scanned.address_type & 1) == (address_type & 1)
            });
            let role = scanned.map_or(role, |scanned| scanned.role);
            let name = scanned.map_or_else(
                || {
                    match role {
                        TerminalRole::Sensor => "TinyGate Sensor",
                        TerminalRole::Controller => "TinyGate Controller",
                    }
                    .to_string()
                },
                |scanned| scanned.name.clone(),
            );
            match ble::connect(address, address_type) {
                Ok(()) => {
                    *pending_connect = Some(PendingConnect {
                        address: display.clone(),
                        name,
                        address_le: address,
                        address_type,
                        role,
                        device: Some(device),
                        deadline: Instant::now() + CONNECT_TIMEOUT,
                    });
                    let _ = ble::prov_notify(&ble_scan::terminal_json(
                        "connecting",
                        Some(&display),
                        None,
                    ));
                }
                Err(err) => {
                    warn!("BLE terminal connect: {err:#}");
                    let _ =
                        ble::prov_notify(&ble_scan::terminal_json("failed", Some(&display), None));
                }
            }
        }
        None => {
            let _ = ble::prov_notify(&ble_scan::terminal_json("invalid", None, None));
        }
    }
}

fn start_scan(scan: &mut Option<ScanCollector>, pending_connect: &Option<PendingConnect>) {
    if scan.is_some() {
        let _ = ble::prov_notify(&ble_scan::scan_started_json());
        return;
    }
    if pending_connect.is_some() {
        let _ = ble::prov_notify(&ble_scan::scan_failed_json("busy"));
        return;
    }
    match ble::scan_start(ble_scan::SCAN_DURATION_MS) {
        Ok(()) => {
            *scan = Some(ScanCollector::new());
            info!(
                "BLE terminal scan started ({} ms)",
                ble_scan::SCAN_DURATION_MS
            );
            let _ = ble::prov_notify(&ble_scan::scan_started_json());
        }
        Err(err) => {
            warn!("BLE terminal scan start: {err:#}");
            let _ = ble::prov_notify(&ble_scan::scan_failed_json("start"));
        }
    }
}

#[embassy_executor::task]
pub async fn provisioning_task(name: String, binding_store: BleStore) {
    wait_for_zigbee().await;
    if let Err(err) = ble::init() {
        warn!("BLE provisioning init: {err:#}");
        return;
    }
    let mut ready = false;
    for _ in 0..100 {
        if ble::ready() {
            ready = true;
            break;
        }
        Timer::after(POLL_INTERVAL).await;
    }
    if !ready {
        warn!("BLE provisioning: host did not become ready");
        return;
    }
    if let Err(err) = ble::prov_start(&name) {
        warn!("BLE provisioning start: {err:#}");
        return;
    }
    info!("BLE provisioning advertising as {name}");
    coex::yield_zigbee();
    let mut zigbee_coex_confirmed = bus::ui_snapshot().zigbee_ready;

    let mut wifi_initialized = false;
    let mut wifi_online = false;
    let mut wifi_keepalive = WifiKeepalive::new();
    let mut sntp: Option<ClockSync> = None;
    let mut sntp_attempted = false;
    let mut time_synced = false;
    let mut wifi_ready = false;
    let mut ble_ready = false;
    let mut scan: Option<ScanCollector> = None;
    let mut pending_connect: Option<PendingConnect> = None;
    let mut active_control: Option<TerminalControl> = None;
    let mut ble_cmd = BleCommandRunner::new();
    let mut ble_store = command::GlobalStore::ble();
    let mut next_gatt_id: u32 = 0;
    let mut last_scan_devices: Vec<ScannedDevice> = Vec::new();
    let mut saved_binding: Option<BleBinding> = None;
    let mut ble_retry_delay = BLE_RETRY_MIN;
    let mut next_binding_retry = Instant::now();

    // Restore Wi-Fi credentials and the last paired BLE terminal from NVS.
    match wifi::load_credentials() {
        Ok(Some((ssid, password))) => match wifi::init() {
            Ok(()) => {
                wifi_initialized = true;
                wifi_keepalive.set_saved(ssid, password, Instant::now());
                step_wifi_keepalive(&mut wifi_keepalive, &mut wifi_online, Instant::now());
                next_binding_retry = Instant::now() + Duration::from_secs(6);
            }
            Err(err) => warn!("Wi-Fi init: {err:#}"),
        },
        Ok(None) => info!("No saved Wi-Fi credentials"),
        Err(err) => warn!("Saved Wi-Fi credentials unavailable: {err:#}"),
    }
    if let Some(binding) = binding_store.load() {
        info!(
            "Saved BLE binding loaded: {} ({})",
            binding.name,
            ble_scan::display_address(binding.address)
        );
        saved_binding = Some(binding);
    }

    loop {
        if let Some((kind, data)) = ble::prov_poll() {
            match kind {
                ble::KIND_WIFI => {
                    if wifi_online {
                        let _ = ble::prov_notify("{\"state\":\"online\"}");
                    } else {
                        let (ssid, password) = split_credentials(&data);
                        let ssid = ssid.to_string();
                        let password = password.to_string();
                        info!(
                            "BLE provisioning: Wi-Fi credentials received (ssid {} bytes)",
                            ssid.len()
                        );
                        if ssid.is_empty() {
                            let _ = ble::prov_notify("{\"state\":\"failed\",\"reason\":\"ssid\"}");
                        } else {
                            if !wifi_initialized {
                                match wifi::init() {
                                    Ok(()) => wifi_initialized = true,
                                    Err(err) => {
                                        warn!("Wi-Fi init: {err:#}");
                                        let _ = ble::prov_notify(
                                            "{\"state\":\"failed\",\"reason\":\"wifi_init\"}",
                                        );
                                        continue;
                                    }
                                }
                            }
                            let _ = ble::prov_notify("{\"state\":\"connecting\"}");
                            wifi_keepalive.set_provisioned(ssid, password, Instant::now());
                            step_wifi_keepalive(
                                &mut wifi_keepalive,
                                &mut wifi_online,
                                Instant::now(),
                            );
                        }
                    }
                }
                ble::KIND_TERMINAL => {
                    let journal_busy = ble_cmd.is_owning_write_lane()
                        || active_control
                            .as_ref()
                            .is_some_and(|c| c.writing_owner == Some(WriteOwner::Journal));
                    handle_terminal(
                        &data,
                        &mut scan,
                        &mut pending_connect,
                        &mut active_control,
                        &mut next_gatt_id,
                        &last_scan_devices,
                        journal_busy,
                    );
                }
                _ => {}
            }
        }

        let mut host_reset = None;
        for _ in 0..MAX_SCAN_EVENTS_PER_TICK {
            match ble::poll_scan_event() {
                Ok(Some(ble::ScanEvent::Report {
                    address,
                    address_type,
                    rssi,
                    data,
                })) => {
                    if let Some(collector) = scan.as_mut() {
                        collector.on_report(address, address_type, rssi, &data);
                    }
                }
                Ok(Some(ble::ScanEvent::Complete(reason))) => {
                    if let Some(collector) = scan.take() {
                        let devices = collector.finish();
                        info!(
                            "BLE terminal scan complete: reason={reason}, compatible={}",
                            devices.len()
                        );
                        for device in &devices {
                            let _ = ble::prov_notify(&device.notification_json());
                        }
                        last_scan_devices = devices;
                        let _ = ble::prov_notify(&ble_scan::scan_complete_json(
                            last_scan_devices.len(),
                        ));
                    }
                }
                Ok(Some(ble::ScanEvent::Reset(reason))) => {
                    host_reset = Some(reason);
                    break;
                }
                Ok(None) => break,
                Err(err) => {
                    warn!("BLE scan event poll: {err:#}");
                    break;
                }
            }
        }
        if let Some(reason) = host_reset {
            warn!("BLE host reset: reason={reason}");
            if scan.take().is_some() {
                let _ = ble::prov_notify(&ble_scan::scan_failed_json("reset"));
            }
            if let Some(pending) = pending_connect.take() {
                let _ = ble::prov_notify(&ble_scan::terminal_json(
                    "failed",
                    Some(&pending.address),
                    None,
                ));
            }
            if let Some(control) = active_control.take() {
                ble_cmd.on_disconnected(&mut ble_store);
                if let Some(device) = control.device {
                    publish_presence(device, false);
                }
                let _ = ble::prov_notify(&ble_scan::terminal_json(
                    "disconnected",
                    Some(&control.address),
                    Some(control.connection),
                ));
            }
            next_binding_retry = Instant::now() + Duration::from_secs(5);
        }

        for _ in 0..MAX_GATT_EVENTS_PER_TICK {
            match ble::poll_gatt_event() {
                Ok(Some(ble::GattEvent::Link { connection, status })) => {
                    if let Some(pending) = pending_connect.take() {
                        if status == 0 {
                            info!(
                                "BLE terminal connected: {} (conn {connection})",
                                pending.address
                            );
                            if let Some(device) = pending.device {
                                publish_presence(device, true);
                            }
                            let binding = BleBinding {
                                name: pending.name.clone(),
                                address: pending.address_le,
                                address_type: pending.address_type,
                                role: pending.role,
                            };
                            binding_store.save(&binding);
                            saved_binding = Some(binding);
                            ble_retry_delay = BLE_RETRY_MIN;
                            next_binding_retry = Instant::now() + Duration::from_secs(15);
                            let _ = ble::prov_notify(&ble_scan::terminal_json(
                                "connected",
                                Some(&pending.address),
                                Some(connection),
                            ));
                            let control = begin_discovery(
                                connection,
                                pending.address,
                                pending.device,
                                &mut next_gatt_id,
                            );
                            active_control = Some(control);
                            if let Some(control) = active_control.as_mut() {
                                pump_brightness(control, &mut next_gatt_id);
                            }
                        } else {
                            warn!(
                                "BLE terminal connect failed: {} status={status}",
                                pending.address
                            );
                            let _ = ble::prov_notify(&ble_scan::terminal_json(
                                "failed",
                                Some(&pending.address),
                                None,
                            ));
                            next_binding_retry = Instant::now() + Duration::from_secs(10);
                        }
                    } else if status == 0 {
                        info!("BLE central link up: conn {connection}");
                    } else {
                        warn!("BLE central link failed: conn {connection} status={status}");
                    }
                }
                Ok(Some(ble::GattEvent::Unlink { connection, reason })) => {
                    if active_control
                        .as_ref()
                        .is_some_and(|control| control.connection == connection)
                        && let Some(control) = active_control.take()
                    {
                        ble_cmd.on_disconnected(&mut ble_store);
                        info!(
                            "BLE terminal disconnected: {} (conn {connection}, reason {reason})",
                            control.address
                        );
                        if let Some(device) = control.device {
                            publish_presence(device, false);
                        }
                        let _ = ble::prov_notify(&ble_scan::terminal_json(
                            "disconnected",
                            Some(&control.address),
                            Some(connection),
                        ));
                        next_binding_retry = Instant::now() + Duration::from_secs(5);
                    }
                }
                Ok(Some(event)) => {
                    handle_control_gatt(
                        event,
                        &mut active_control,
                        &mut next_gatt_id,
                        &mut ble_cmd,
                        &mut ble_store,
                    );
                }
                Ok(None) => break,
                Err(err) => {
                    warn!("BLE GATT event poll: {err:#}");
                    break;
                }
            }
        }

        check_control_timeouts(
            &mut active_control,
            &mut next_gatt_id,
            &mut ble_cmd,
            &mut ble_store,
        );

        let link_state = active_control
            .as_ref()
            .map_or(LinkState::default(), |control| LinkState {
                connected_device: control.device,
                ready: control.step == ControlStep::Ready,
                current_brightness: control.brightness,
                power_ready: control.power_value_handle != 0,
                current_power: control.power,
                phone_write_busy: control.writing_owner == Some(WriteOwner::Phone),
            });
        match ble_cmd.poll(Instant::now(), &mut ble_store, link_state) {
            Some(BleAction::WriteBrightness { value }) => {
                if let Some(control) = active_control.as_mut()
                    && control.writing.is_none()
                    && control.writing_power.is_none()
                    && control.step == ControlStep::Ready
                {
                    let request = self::next_gatt_id(&mut next_gatt_id);
                    match ble::write(control.connection, control.value_handle, &[value], request) {
                        Ok(()) => {
                            control.writing = Some(value);
                            control.writing_owner = Some(WriteOwner::Journal);
                            control.write_request = Some(request);
                            control.confirm_deadline = None;
                        }
                        Err(_) => ble_cmd.on_write_submit_failed(&mut ble_store, link_state),
                    }
                } else {
                    ble_cmd.on_write_submit_failed(&mut ble_store, link_state);
                }
            }
            Some(BleAction::WritePower { on }) => {
                if let Some(control) = active_control.as_mut()
                    && control.writing.is_none()
                    && control.writing_power.is_none()
                    && control.step == ControlStep::Ready
                    && control.power_value_handle != 0
                {
                    let request = self::next_gatt_id(&mut next_gatt_id);
                    match ble::write(
                        control.connection,
                        control.power_value_handle,
                        &[u8::from(on)],
                        request,
                    ) {
                        Ok(()) => {
                            control.writing_power = Some(on);
                            control.writing_owner = Some(WriteOwner::Journal);
                            control.write_request = Some(request);
                            control.confirm_deadline = None;
                        }
                        Err(_) => ble_cmd.on_write_submit_failed(&mut ble_store, link_state),
                    }
                } else {
                    ble_cmd.on_write_submit_failed(&mut ble_store, link_state);
                }
            }
            None => {
                if !ble_cmd.is_owning_write_lane()
                    && let Some(control) = active_control.as_mut()
                    && control.writing_owner == Some(WriteOwner::Journal)
                {
                    control.writing = None;
                    control.writing_power = None;
                    control.writing_owner = None;
                    control.write_request = None;
                    control.confirm_deadline = None;
                    pump_brightness(control, &mut next_gatt_id);
                }
            }
        }

        if pending_connect
            .as_ref()
            .is_some_and(|pending| Instant::now() >= pending.deadline)
            && let Some(pending) = pending_connect.take()
        {
            warn!("BLE terminal connect timed out: {}", pending.address);
            let _ = ble::prov_notify(&ble_scan::terminal_json(
                "failed",
                Some(&pending.address),
                None,
            ));
            next_binding_retry = Instant::now() + Duration::from_secs(10);
        }

        if !zigbee_coex_confirmed && bus::ui_snapshot().zigbee_ready {
            zigbee_coex_confirmed = true;
            coex::yield_zigbee();
        }

        let now = Instant::now();
        let was_wifi_online = wifi_online;
        let wifi_status = step_wifi_keepalive(&mut wifi_keepalive, &mut wifi_online, now);
        if wifi_online && !was_wifi_online {
            if let Err(err) = wifi::apply_runtime_keepalive() {
                warn!("Wi-Fi keepalive re-apply failed: {err:#}");
            }
            let settle_until = now + Duration::from_secs(6);
            if next_binding_retry < settle_until {
                next_binding_retry = settle_until;
            }
        }
        let wifi_snap = link_snapshot(&wifi_status);

        // A saved pairing may come online later (e.g. terminal rebooted while
        // the gateway was down); retry with bounded backoff, and defer while
        // Wi-Fi is actively connecting/scanning so Wi-Fi keeps 2.4 GHz priority.
        if active_control.is_none()
            && pending_connect.is_none()
            && scan.is_none()
            && now >= next_binding_retry
            && !wifi_keepalive.should_yield_ble_retry(&wifi_snap)
            && let Some(binding) = saved_binding.as_ref()
        {
            let display = ble_scan::display_address(binding.address);
            let device = ble_device_id(binding.address);
            let pending = PendingConnect {
                address: display.clone(),
                name: binding.name.clone(),
                address_le: binding.address,
                address_type: binding.address_type,
                role: binding.role,
                device,
                deadline: now + CONNECT_TIMEOUT,
            };
            match ble::connect(binding.address, binding.address_type) {
                Ok(()) => {
                    info!("BLE auto-connect retry: {} ({display})", binding.name);
                    pending_connect = Some(pending);
                    next_binding_retry = now + ble_retry_delay;
                    ble_retry_delay = next_backoff(ble_retry_delay, BLE_RETRY_MAX);
                }
                Err(err) => {
                    debug!("BLE auto-connect retry deferred: {err:#}");
                    next_binding_retry = now + BLE_RETRY_MIN;
                }
            }
        }

        // Status page indicators follow the live driver state, not just the
        // provisioning transition (an uplink that drops turns the icon off).
        if wifi_status.has_ip != wifi_ready {
            wifi_ready = wifi_status.has_ip;
            bus::set_wifi_ready(wifi_status.has_ip);
        }
        let links_up = connectivity::ble_links() > 0;
        if links_up != ble_ready {
            ble_ready = links_up;
            bus::set_ble_ready(links_up);
        }

        if wifi_online && !sntp_attempted {
            sntp_attempted = true;
            match ClockSync::start() {
                Ok(client) => {
                    info!("SNTP started, waiting for wall clock");
                    sntp = Some(client);
                }
                Err(err) => warn!("SNTP start: {err:#}"),
            }
        }

        if !time_synced
            && let Some(client) = sntp.as_ref()
            && client.synced()
        {
            time_synced = true;
            bus::set_time_synced(true);
            command::set_network_time(crate::drivers::sys::unix_millis());
            info!(
                "SNTP synced, wall clock valid (epoch {})",
                unix_seconds().unwrap_or(0)
            );
        }

        Timer::after(POLL_INTERVAL).await;
    }
}

/// Starting NimBLE while the Zigbee coordinator forms its first network can
/// stall BDB formation on a virgin `zb_nvs` partition. Bounded wait keeps
/// provisioning available even if the radio stack fails.
async fn wait_for_zigbee() {
    let mut waited = Duration::from_millis(0);
    while !bus::ui_snapshot().zigbee_ready && waited < ZIGBEE_SETTLE_TIMEOUT {
        Timer::after(POLL_INTERVAL).await;
        waited += POLL_INTERVAL;
    }
    if !bus::ui_snapshot().zigbee_ready {
        warn!("BLE provisioning: Zigbee not ready after {ZIGBEE_SETTLE_TIMEOUT:?}, continuing");
    }
}

fn split_credentials(data: &str) -> (&str, &str) {
    let data = data.trim_end_matches(['\r', '\0']);
    match data.split_once('\n') {
        Some((ssid, password)) => (ssid.trim_end_matches('\r'), password.trim_end_matches('\r')),
        None => (data, ""),
    }
}
