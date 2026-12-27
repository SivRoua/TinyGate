//! Zigbee access: one coordinator task owns the C radio for the firmware run.
//!
//! Presence, discovery, reporting and command execution are one policy state
//! machine in [`service`]; this module only adapts it to the real C driver.
mod service;

pub use service::Service;

use crate::drivers::radio::zigbee::{Coordinator, Radio};
use crate::gateway::command::GlobalStore;
use embassy_time::Timer;
use log::warn;
use std::sync::atomic::{AtomicBool, Ordering};

static REOPEN_JOIN: AtomicBool = AtomicBool::new(false);

pub fn request_permit_join() {
    REOPEN_JOIN.store(true, Ordering::Release);
}
use service::{EVENTS_PER_TICK, TICK};

#[embassy_executor::task]
pub async fn coordinator_service() {
    let mut radio = Coordinator::new()
        .map_err(|err| warn!("Zigbee init: {err:#}"))
        .ok();
    let mut service = Service::new(GlobalStore::zigbee());
    loop {
        if REOPEN_JOIN.swap(false, Ordering::AcqRel) {
            service.reopen_join();
        }
        if let Some(radio) = radio.as_mut() {
            match radio.status() {
                Ok(status) => service.status(status, radio),
                Err(err) => warn!("Zigbee status: {err:#}"),
            }
            for _ in 0..EVENTS_PER_TICK {
                match radio.poll() {
                    Ok(Some(event)) => service.event(event),
                    Ok(None) => break,
                    Err(err) => {
                        warn!("Zigbee poll: {err:#}");
                        break;
                    }
                }
            }
        }
        service.tick(radio.as_mut().map(|radio| radio as &mut dyn Radio));
        Timer::after(TICK).await;
    }
}
