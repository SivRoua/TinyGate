//! Firmware composition root: board probes, identity, UI thread, main executor.
use crate::gateway::{self, command, identity};
use crate::ui::{self, Ui};
use anyhow::Result;
use embassy_executor::{Executor, SpawnError, SpawnToken, Spawner};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use log::info;
use static_cell::StaticCell;

pub mod board;
mod runtime;

static UI_EXECUTOR: StaticCell<Executor> = StaticCell::new();
static MAIN_EXECUTOR: StaticCell<Executor> = StaticCell::new();

/// Assemble the gateway and run the dual-executor loop. Never returns while
/// the firmware is healthy.
pub fn run() -> Result<()> {
    let hardware = board::Hardware::probe();
    hardware.log_system()?;

    let identity = boot_identity();
    info!(
        "Identity: gateway_id={} boot_id={} boot_counter={}",
        identity.gateway_id(),
        identity.boot_id,
        identity.boot_counter
    );

    spawn_ui(Ui::new())?;
    MAIN_EXECUTOR
        .init(Executor::new())
        .run(|spawner| spawn(spawner, gateway::access::zigbee::coordinator_service()))
}

fn boot_identity() -> identity::Identity {
    match EspDefaultNvsPartition::take() {
        Ok(partition) => {
            let identity = identity::Identity::from_partition(partition.clone());
            if let Err(err) = command::init(partition) {
                log::warn!("Command journal unavailable: {err:#}");
            }
            identity
        }
        Err(_) => identity::Identity::load(),
    }
}

/// The screen gets its own low-priority executor thread. Without a panel the
/// firmware keeps running degraded and the thread is never created.
fn spawn_ui(screen: Option<Ui>) -> Result<()> {
    let Some(screen) = screen else {
        return Ok(());
    };
    std::thread::Builder::new()
        .name("ui".into())
        .stack_size(12 * 1024)
        .spawn(move || {
            UI_EXECUTOR
                .init(Executor::new())
                .run(|spawner| spawn(spawner, ui::task::ui_task(screen)))
        })?;
    Ok(())
}

fn spawn(spawner: Spawner, task: Result<SpawnToken<impl Sized>, SpawnError>) {
    match task {
        Ok(token) => spawner.spawn(token),
        Err(err) => log::error!("Could not spawn task: {err:?}"),
    }
}
