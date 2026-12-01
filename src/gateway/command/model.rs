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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetPower {
    pub command_id: String,
    pub device: crate::gateway::model::DeviceId,
    pub endpoint: u8,
    pub on: bool,
    /// Backend-assigned expiry; local callers must pass None.
    pub expires_at_ms: Option<u64>,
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
    pub command: SetPower,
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
    pub command: SetPower,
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
