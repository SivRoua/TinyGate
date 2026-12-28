//! Transport-independent set_power ingress and durable result outbox.
mod journal;
pub mod model;

pub(crate) use model::utc_now;
pub use model::{
    Action, Command, Failure, MAX_BRIGHTNESS, MAX_COMMAND_ID_BYTES, MAX_TTL_MS, Outcome, Protocol,
    ResultEvent, Store, SubmitError, Work, set_network_time,
};

use embassy_time::{Duration, Instant};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use journal::Journal;
use std::sync::{Mutex, MutexGuard, OnceLock};

static JOURNAL: OnceLock<Mutex<Journal>> = OnceLock::new();

/// Firmware panics abort, so poisoning only matters to host tests; recovering
/// the guard keeps a failed test from cascading into unrelated tests.
fn journal() -> Option<MutexGuard<'static, Journal>> {
    JOURNAL
        .get()
        .map(|journal| journal.lock().unwrap_or_else(|poison| poison.into_inner()))
}

pub(crate) fn init(partition: EspDefaultNvsPartition) -> anyhow::Result<()> {
    let journal = Journal::open(partition)?;
    JOURNAL
        .set(Mutex::new(journal))
        .map_err(|_| anyhow::anyhow!("command journal already initialized"))
}

/// Queue a backend command. An accepted or final outcome is emitted through the outbox.
pub fn submit(command: Command) -> Result<(), SubmitError> {
    if command.expires_at_ms.is_none() {
        return Err(SubmitError::Invalid);
    }
    enqueue(command, None)
}

/// Local entry point for a controller or hardware bring-up. Does not require SNTP.
pub fn submit_local(command: Command, timeout_ms: u64) -> Result<(), SubmitError> {
    if command.expires_at_ms.is_some() || !(100..=MAX_TTL_MS).contains(&timeout_ms) {
        return Err(SubmitError::Invalid);
    }
    enqueue(
        command,
        Some(Instant::now() + Duration::from_millis(timeout_ms)),
    )
}

fn enqueue(command: Command, local_deadline: Option<Instant>) -> Result<(), SubmitError> {
    if !command.is_valid() {
        return Err(SubmitError::Invalid);
    }
    journal()
        .ok_or(SubmitError::StorageUnavailable)?
        .enqueue(command, local_deadline)
}

/// Undelivered outcomes survive restart. A later terminal outcome can replace Accepted.
pub fn pending_results() -> Vec<ResultEvent> {
    journal().map_or_else(Vec::new, |journal| journal.pending_results())
}

/// Call only after delivery. If the outcome changed in the meantime, it stays pending.
pub fn acknowledge(result: &ResultEvent) -> anyhow::Result<()> {
    journal()
        .ok_or_else(|| anyhow::anyhow!("command journal unavailable"))?
        .acknowledge(result)
}

/// Acknowledge pending results of locally-originated commands (`expires_at_ms.is_none()`,
/// i.e. LAN HTTP or local automation rules) so their NVS journal slots recycle cleanly
/// without being published as bogus Cloud MQTT `command_results`.
pub fn acknowledge_local_results() -> usize {
    let local: Vec<ResultEvent> = pending_results()
        .into_iter()
        .filter(|result| result.command.expires_at_ms.is_none())
        .collect();
    let mut acked = 0usize;
    for result in &local {
        if acknowledge(result).is_ok() {
            acked += 1;
        }
    }
    acked
}

/// Production adapter for [`Store`]. The journal stays behind its own mutex so
/// ingress and the access service never share a mutable borrow.
pub struct GlobalStore(Protocol);

impl GlobalStore {
    pub fn zigbee() -> Self {
        Self(Protocol::Zigbee)
    }
    pub fn ble() -> Self {
        Self(Protocol::Ble)
    }
}

impl Store for GlobalStore {
    fn next(&mut self, recovery: bool) -> Option<Work> {
        journal()?.next_work(self.0, recovery)
    }

    fn record(&mut self, command_id: &str, outcome: Outcome) -> anyhow::Result<()> {
        journal()
            .ok_or_else(|| anyhow::anyhow!("command journal unavailable"))?
            .record(command_id, outcome)
    }
}
