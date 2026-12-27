//! ESP32-C6 internal die temperature sensor (`tg_temperature`).
//!
//! Single-owner Rust facade over `components/tg_temperature`. Measures SoC die
//! temperature (not ambient) for gateway thermal diagnostics on OLED & LAN API.
use crate::drivers::lease::{Lease, check};
use anyhow::Result;
use esp_idf_svc::sys;
use std::sync::atomic::AtomicBool;

static OWNED: AtomicBool = AtomicBool::new(false);

pub struct ChipTemp {
    lease: Lease,
}

impl ChipTemp {
    /// Initialize the internal temperature sensor for `[min_celsius, max_celsius]`.
    pub fn new(min_celsius: i32, max_celsius: i32) -> Result<Self> {
        let mut lease = Lease::acquire(&OWNED, "Temperature")?;
        // SAFETY: `Lease` guarantees single initialization and serialized calls.
        if let Err(err) = check(
            unsafe { sys::tg_temperature_init(min_celsius, max_celsius) },
            "Temperature init",
        ) {
            lease.release();
            return Err(err);
        }
        Ok(Self { lease })
    }

    pub fn read(&mut self) -> Result<f32> {
        self.lease.ensure()?;
        let mut celsius = 0.0_f32;
        // SAFETY: Valid writable pointer; single owner holds `&mut self`.
        check(
            unsafe { sys::tg_temperature_read(&mut celsius) },
            "Temperature read",
        )?;
        Ok(celsius)
    }
}

impl Drop for ChipTemp {
    fn drop(&mut self) {
        if self.lease.is_active() {
            // SAFETY: Owned by `self`; retain ownership if deinit fails.
            let ok = unsafe { sys::tg_temperature_deinit() } == 0;
            if ok {
                self.lease.release();
            }
        }
    }
}
