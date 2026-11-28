//! Transport-independent set_power ingress and durable result outbox.
mod journal;
pub mod model;

pub use model::Work;
pub(crate) use model::utc_now;
pub use model::{
    Failure, MAX_COMMAND_ID_BYTES, MAX_TTL_MS, Outcome, ResultEvent, SetPower, Store, SubmitError,
    set_network_time,
};

use crate::gateway::device::DeviceId;
use embassy_time::{Duration, Instant};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use journal::Journal;
use std::sync::{Mutex, OnceLock};

static JOURNAL: OnceLock<Mutex<Journal>> = OnceLock::new();

pub(crate) fn init(partition: EspDefaultNvsPartition) -> anyhow::Result<()> {
    let journal = Journal::open(partition)?;
    JOURNAL
        .set(Mutex::new(journal))
        .map_err(|_| anyhow::anyhow!("command journal already initialized"))
}

/// Queue a backend command. An accepted or final outcome is emitted through the outbox.
pub fn submit(command: SetPower) -> Result<(), SubmitError> {
    if command.expires_at_ms.is_none() {
        return Err(SubmitError::Invalid);
    }
    enqueue(command, None)
}

/// Local entry point for a controller or hardware bring-up. Does not require SNTP.
pub fn submit_local(command: SetPower, timeout_ms: u64) -> Result<(), SubmitError> {
    if command.expires_at_ms.is_some() || !(100..=MAX_TTL_MS).contains(&timeout_ms) {
        return Err(SubmitError::Invalid);
    }
    enqueue(
        command,
        Some(Instant::now() + Duration::from_millis(timeout_ms)),
    )
}

fn enqueue(command: SetPower, local_deadline: Option<Instant>) -> Result<(), SubmitError> {
    if command.command_id.is_empty()
        || command.command_id.len() > MAX_COMMAND_ID_BYTES
        || DeviceId::from_ieee(command.device.ieee()).is_none()
        || !(1..=240).contains(&command.endpoint)
    {
        return Err(SubmitError::Invalid);
    }
    let journal = JOURNAL.get().ok_or(SubmitError::StorageUnavailable)?;
    journal.lock().unwrap().enqueue(command, local_deadline)
}

/// Undelivered outcomes survive restart. A later terminal outcome can replace Accepted.
pub fn pending_results() -> Vec<ResultEvent> {
    JOURNAL.get().map_or_else(Vec::new, |journal| {
        journal.lock().unwrap().pending_results()
    })
}

/// Call only after delivery. If the outcome changed in the meantime, it stays pending.
pub fn acknowledge(result: &ResultEvent) -> anyhow::Result<()> {
    let journal = JOURNAL
        .get()
        .ok_or_else(|| anyhow::anyhow!("command journal unavailable"))?;
    journal.lock().unwrap().acknowledge(result)
}

/// Production adapter for [`Store`]. The journal stays behind its own mutex so
/// ingress and the access service never share a mutable borrow.
pub struct GlobalStore;

impl Store for GlobalStore {
    fn next(&mut self, recovery: bool) -> Option<Work> {
        JOURNAL.get()?.lock().unwrap().next_work(recovery)
    }

    fn record(&mut self, command_id: &str, outcome: Outcome) -> anyhow::Result<()> {
        JOURNAL
            .get()
            .ok_or_else(|| anyhow::anyhow!("command journal unavailable"))?
            .lock()
            .unwrap()
            .record(command_id, outcome)
    }
}
