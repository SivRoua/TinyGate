//! UI reads a snapshot. Uplink and local rules receive independent, bounded feeds.
//! Command delivery uses the durable command journal, separate from telemetry.
use crate::gateway::model::{GatewayEvent, Property, Value};
use core::cell::Cell;
use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex};
use embassy_sync::channel::{Channel, Receiver};
use embassy_time::Instant;
use std::sync::atomic::{AtomicU32, Ordering};

pub const CAPACITY: usize = 32;
pub const RULES_CAPACITY: usize = 16;
/// Number of per-property readouts the UI can show at once (rows 4..=7).
pub const LATEST_SLOTS: usize = 5;
pub type UplinkReceiver = Receiver<'static, CriticalSectionRawMutex, GatewayEvent, CAPACITY>;
pub type RulesReceiver = Receiver<'static, CriticalSectionRawMutex, GatewayEvent, RULES_CAPACITY>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum UiPage {
    #[default]
    Home,
    Overview,
    Network,
    Storage,
}

impl UiPage {
    pub fn next(self) -> Self {
        match self {
            Self::Home => Self::Overview,
            Self::Overview => Self::Network,
            Self::Network => Self::Storage,
            Self::Storage => Self::Home,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PowerUiState {
    #[default]
    Unavailable,
    Unarmed,
    Armed,
    MainsLost,
    SafeOff,
}

#[derive(Clone, Copy)]
pub struct UiSnapshot {
    pub zigbee_ready: bool,
    /// Wi-Fi station has an IPv4 uplink address.
    pub wifi_ready: bool,
    /// At least one BLE terminal link is connected.
    pub ble_ready: bool,
    /// SNTP has completed at least one successful sync; the wall clock is valid.
    pub time_synced: bool,
    /// Cloud MQTT uplink session is connected.
    pub mqtt_ready: bool,
    /// Current IPv4 station address when online.
    pub ip: Option<[u8; 4]>,
    pub peer: Option<(u16, bool)>,
    /// Latest value per property; one OLED row each so several sensors can be
    /// visible at the same time instead of overwriting a single line.
    pub latest: [Option<(Property, Value)>; LATEST_SLOTS],
    /// The provisioning QR owns the panel while this is true.
    pub provisioning_active: bool,
    /// Short press on the full-screen QR switches to the provisioning code page.
    pub provisioning_code_view: bool,
    /// Active OLED page cycled by short-pressing the physical button.
    pub page: UiPage,
    /// SD card & local automation rule status shown on the Storage page.
    pub sd_mounted: bool,
    pub sd_mib: u32,
    pub rule_count: u8,
    pub rules_fired: u32,
    pub offline_pending_bytes: u32,
    pub offline_replayed: u32,
    pub offline_dropped: u32,
    /// Supercapacitor mains-loss monitor state.
    pub power_state: PowerUiState,
    /// ESP32-C6 internal die temperature (Celsius) and free heap (KiB).
    pub soc_temp_c: Option<f32>,
    pub free_heap_kb: u32,
    /// Transient status banner (e.g. `ZB JOIN OPEN 60S`) and its expiry tick.
    pub banner: Option<&'static str>,
    pub banner_until_ms: u64,
    /// Incremented on every handled physical button event; resets UI idle timer.
    pub activity_seq: u32,
}

impl Default for UiSnapshot {
    fn default() -> Self {
        Self {
            zigbee_ready: false,
            wifi_ready: false,
            ble_ready: false,
            time_synced: false,
            mqtt_ready: false,
            ip: None,
            peer: None,
            latest: [None; LATEST_SLOTS],
            provisioning_active: false,
            provisioning_code_view: false,
            page: UiPage::Home,
            sd_mounted: false,
            sd_mib: 0,
            rule_count: 0,
            rules_fired: 0,
            offline_pending_bytes: 0,
            offline_replayed: 0,
            offline_dropped: 0,
            power_state: PowerUiState::Unavailable,
            soc_temp_c: None,
            free_heap_kb: 0,
            banner: None,
            banner_until_ms: 0,
            activity_seq: 0,
        }
    }
}

static UI: Mutex<CriticalSectionRawMutex, Cell<UiSnapshot>> = Mutex::new(Cell::new(UiSnapshot {
    zigbee_ready: false,
    wifi_ready: false,
    ble_ready: false,
    time_synced: false,
    mqtt_ready: false,
    ip: None,
    peer: None,
    latest: [None; LATEST_SLOTS],
    provisioning_active: false,
    provisioning_code_view: false,
    page: UiPage::Home,
    sd_mounted: false,
    sd_mib: 0,
    rule_count: 0,
    rules_fired: 0,
    offline_pending_bytes: 0,
    offline_replayed: 0,
    offline_dropped: 0,
    power_state: PowerUiState::Unavailable,
    soc_temp_c: None,
    free_heap_kb: 0,
    banner: None,
    banner_until_ms: 0,
    activity_seq: 0,
}));
static UPLINK: Channel<CriticalSectionRawMutex, GatewayEvent, CAPACITY> = Channel::new();
static UPLINK_DROPPED: AtomicU32 = AtomicU32::new(0);
static RULES: Channel<CriticalSectionRawMutex, GatewayEvent, RULES_CAPACITY> = Channel::new();
static RULES_DROPPED: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn publish(event: GatewayEvent) {
    UI.lock(|snapshot| {
        let mut state = snapshot.get();
        match event {
            GatewayEvent::RadioZigbee { ready } => state.zigbee_ready = ready,
            GatewayEvent::PeerPresence {
                device,
                address,
                online,
            } => {
                if device.ble_address().is_none() {
                    state.peer = Some((address, online));
                }
            }
            GatewayEvent::Property {
                property, value, ..
            } => {
                let slot = state.latest.iter().position(|entry| {
                    entry.is_some_and(|(known, _)| known.name() == property.name())
                });
                let index = match slot {
                    Some(index) => index,
                    None => match state.latest.iter().position(|entry| entry.is_none()) {
                        Some(index) => index,
                        None => {
                            state.latest.rotate_left(1);
                            LATEST_SLOTS - 1
                        }
                    },
                };
                state.latest[index] = Some((property, value));
            }
        }
        snapshot.set(state);
    });
    if UPLINK.try_send(event).is_err() {
        UPLINK_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
    if RULES.try_send(event).is_err() {
        RULES_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn ui_snapshot() -> UiSnapshot {
    UI.lock(Cell::get)
}

pub fn set_provisioning_active(active: bool) {
    update(|state| {
        if state.provisioning_active != active {
            state.provisioning_code_view = false;
        }
        state.provisioning_active = active;
    });
}

pub fn toggle_provisioning_qr() -> bool {
    let mut next = false;
    update(|state| {
        state.provisioning_active = !state.provisioning_active;
        state.provisioning_code_view = false;
        next = state.provisioning_active;
    });
    next
}

pub fn next_ui_page() -> UiPage {
    let mut page = UiPage::Home;
    update(|state| {
        if state.provisioning_active {
            if !state.provisioning_code_view {
                state.provisioning_code_view = true;
            } else {
                state.provisioning_active = false;
                state.provisioning_code_view = false;
                state.page = UiPage::Overview;
            }
        } else {
            state.page = state.page.next();
        }
        page = state.page;
    });
    page
}

/// Return the normal page cycle to HOME (used by the 30 s idle timeout).
pub fn return_home() -> bool {
    let mut changed = false;
    update(|state| {
        if !state.provisioning_active && state.page != UiPage::Home {
            state.page = UiPage::Home;
            changed = true;
        }
    });
    changed
}

pub fn note_ui_activity() {
    update(|state| state.activity_seq = state.activity_seq.wrapping_add(1));
}

pub fn set_wifi_ready(ready: bool) {
    update(|state| state.wifi_ready = ready);
}

pub fn set_ip(ip: Option<[u8; 4]>) {
    update(|state| state.ip = ip);
}

pub fn set_mqtt_ready(ready: bool) {
    update(|state| state.mqtt_ready = ready);
}

pub fn set_ble_ready(ready: bool) {
    update(|state| state.ble_ready = ready);
}

pub fn set_time_synced(synced: bool) {
    update(|state| state.time_synced = synced);
}

pub fn set_power_ui(power_state: PowerUiState) {
    update(|state| state.power_state = power_state);
}

pub fn set_board_health(soc_temp_c: Option<f32>, free_heap_kb: u32) {
    update(|state| {
        state.soc_temp_c = soc_temp_c;
        state.free_heap_kb = free_heap_kb;
    });
}

pub fn set_storage_ui(
    sd_mounted: bool,
    sd_mib: u32,
    rule_count: u8,
    rules_fired: u32,
    offline_pending_bytes: u32,
    offline_replayed: u32,
    offline_dropped: u32,
) {
    update(|state| {
        state.sd_mounted = sd_mounted;
        state.sd_mib = sd_mib;
        state.rule_count = rule_count;
        state.rules_fired = rules_fired;
        state.offline_pending_bytes = offline_pending_bytes;
        state.offline_replayed = offline_replayed;
        state.offline_dropped = offline_dropped;
    });
}

pub fn set_ui_banner(text: &'static str, duration_ms: u64) {
    let until = Instant::now().as_millis().saturating_add(duration_ms);
    update(|state| {
        state.banner = Some(text);
        state.banner_until_ms = until;
    });
}

fn update(change: impl FnOnce(&mut UiSnapshot)) {
    UI.lock(|snapshot| {
        let mut state = snapshot.get();
        change(&mut state);
        snapshot.set(state);
    });
}

/// Intended for the single uplink task. A slow consumer can lose observations.
pub fn uplink_receiver() -> UplinkReceiver {
    UPLINK.receiver()
}

pub fn uplink_dropped() -> u32 {
    UPLINK_DROPPED.load(Ordering::Relaxed)
}

/// Intended for the single local-rules task. A slow rule consumer drops new
/// observations without stalling UI snapshots or cloud uplink.
pub fn rules_receiver() -> RulesReceiver {
    RULES.receiver()
}

pub fn rules_dropped() -> u32 {
    RULES_DROPPED.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_ui_snapshot_keeps_up_with_a_stalled_uplink() {
        let _lock = TEST_LOCK.lock().unwrap();
        let receiver = uplink_receiver();
        while receiver.try_receive().is_ok() {}
        let before_drops = uplink_dropped();

        for i in 0..(CAPACITY + 4) {
            publish(GatewayEvent::Property {
                device: crate::gateway::model::DeviceId::from_ieee([1, 2, 3, 4, 5, 6, 7, 8])
                    .unwrap(),
                endpoint: 1,
                property: crate::gateway::model::TEMPERATURE,
                value: Value::Number(20.0 + i as f32),
            });
        }

        assert!(uplink_dropped() >= before_drops + 4);
        assert_eq!(
            ui_snapshot().latest[0],
            Some((
                crate::gateway::model::TEMPERATURE,
                Value::Number(20.0 + (CAPACITY + 3) as f32)
            ))
        );
        while receiver.try_receive().is_ok() {}
    }
}
