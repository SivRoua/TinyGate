//! Transport-independent command vocabulary and the store seam.
use embassy_time::{Duration, Instant};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

pub const MAX_TTL_MS: u64 = 30_000;
pub const MAX_COMMAND_ID_BYTES: usize = 128;

static NETWORK_TIME: Mutex<Option<(u64, Instant)>> = Mutex::new(None);

/// Call after a trusted clock synchronization. Clear on loss of clock validity.
pub fn set_network_time(epoch_ms: Option<u64>) {
    *network_time() = epoch_ms.map(|ms| (ms, Instant::now()));
}

pub(crate) fn utc_now() -> Option<u64> {
    network_time().map(|(ms, instant)| ms.saturating_add(instant.elapsed().as_millis()))
}

/// Firmware panics abort, so a poisoned clock lock can only appear in host
/// tests; recovering the guard keeps one failed test from cascading.
fn network_time() -> std::sync::MutexGuard<'static, Option<(u64, Instant)>> {
    NETWORK_TIME
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

pub const MAX_BRIGHTNESS: u8 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Zigbee,
    Ble,
}

impl crate::gateway::model::DeviceId {
    pub fn protocol(self) -> Protocol {
        match self {
            Self::Zigbee(_) => Protocol::Zigbee,
            Self::Ble(_) => Protocol::Ble,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    SetPower(bool),
    SetBrightness(u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub command_id: String,
    pub device: crate::gateway::model::DeviceId,
    pub endpoint: u8,
    pub action: Action,
    pub expires_at_ms: Option<u64>,
}

impl Command {
    pub fn set_power(
        command_id: String,
        device: crate::gateway::model::DeviceId,
        endpoint: u8,
        on: bool,
        expires_at_ms: Option<u64>,
    ) -> Self {
        Self {
            command_id,
            device,
            endpoint,
            action: Action::SetPower(on),
            expires_at_ms,
        }
    }
    pub fn set_brightness(
        command_id: String,
        device: crate::gateway::model::DeviceId,
        endpoint: u8,
        value: u8,
        expires_at_ms: Option<u64>,
    ) -> Self {
        Self {
            command_id,
            device,
            endpoint,
            action: Action::SetBrightness(value),
            expires_at_ms,
        }
    }
    pub fn is_valid(&self) -> bool {
        !self.command_id.is_empty()
            && self.command_id.len() <= MAX_COMMAND_ID_BYTES
            && match (self.device, self.action) {
                (crate::gateway::model::DeviceId::Zigbee(ieee), Action::SetPower(_)) => {
                    ieee != [0; 8] && ieee != [0xff; 8] && (1..=240).contains(&self.endpoint)
                }
                (crate::gateway::model::DeviceId::Ble(mac), Action::SetBrightness(value)) => {
                    mac != [0; 6]
                        && mac != [0xff; 6]
                        && self.endpoint == 1
                        && value <= MAX_BRIGHTNESS
                }
                (crate::gateway::model::DeviceId::Ble(mac), Action::SetPower(_)) => {
                    mac != [0; 6] && mac != [0xff; 6] && self.endpoint == 2
                }
                _ => false,
            }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    ClockUnsynced,
    DeviceOffline,
    UnsupportedAction,
    DeviceTimeout,
    ExecutionUncertain,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Accepted,
    Succeeded,
    Failed(Failure),
    Expired,
}

impl Outcome {
    pub(crate) fn terminal(self) -> bool {
        self != Self::Accepted
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultEvent {
    pub command: Command,
    pub outcome: Outcome,
}

#[derive(Debug)]
pub enum SubmitError {
    Invalid,
    Conflict,
    Full,
    StorageUnavailable,
}

pub struct Work {
    pub command: Command,
    pub local_deadline: Option<Instant>,
    pub recovery: bool,
    pub was_accepted: bool,
}

impl Work {
    pub fn deadline(&self) -> Result<Instant, Outcome> {
        if let Some(expires) = self.command.expires_at_ms {
            let now = utc_now().ok_or(Outcome::Failed(Failure::ClockUnsynced))?;
            let left = expires
                .checked_sub(now)
                .filter(|left| *left > 0)
                .ok_or(Outcome::Expired)?;
            Ok(Instant::now() + Duration::from_millis(left.min(MAX_TTL_MS)))
        } else {
            self.local_deadline
                .ok_or(Outcome::Failed(Failure::ExecutionUncertain))
        }
    }
}

/// The durable side of the command pipeline. The access service only needs
/// these two operations, so tests can drive it with an in-memory store.
pub trait Store {
    fn next(&mut self, recovery: bool) -> Option<Work>;
    fn record(&mut self, command_id: &str, outcome: Outcome) -> anyhow::Result<()>;
}
