//! Supercapacitor hold-up & mains-loss detection facade (`components/tg_power`).
//!
//! Board3 wiring (`docs/power-driver.md`):
//! - GPIO14 (`POWER_FAIL`): HIGH when external 5 V supply is lost, LOW when OK.
//! - GPIO18 (`PWR_HOLD`): asserted HIGH on `init()` to latch boost supply;
//!   released LOW by `shutdown()` after emergency flush completes.
//! - ADC (`CAP_SENSE`) is disabled on Board3 (GPIO6 belongs to U4 green LED).
use crate::drivers::lease::{Lease, check};
use anyhow::Result;
use esp_idf_svc::sys;
use std::sync::atomic::AtomicBool;

static OWNED: AtomicBool = AtomicBool::new(false);

pub struct Power {
    lease: Lease,
}

impl Power {
    /// Assert `GPIO18` (PWR_HOLD) and attach the `GPIO14` (POWER_FAIL) interrupt.
    pub fn new() -> Result<Self> {
        let mut lease = Lease::acquire(&OWNED, "Power")?;
        // SAFETY: single-owner initialization protected by `Lease`.
        if let Err(err) = check(unsafe { sys::tg_power_init() }, "Power init") {
            lease.release();
            return Err(err);
        }
        Ok(Self { lease })
    }

    /// True when `GPIO14` reads HIGH (external supply absent).
    pub fn mains_lost(&self) -> bool {
        self.lease.is_active() && unsafe { sys::tg_power_mains_lost() }
    }

    /// Capacitor voltage in volts, or `0.0` when ADC sampling is disabled (Board3).
    pub fn rail_voltage(&self) -> f32 {
        if !self.lease.is_active() {
            return 0.0;
        }
        unsafe { sys::tg_power_rail_voltage() }
    }

    /// Explicitly control `GPIO18` boost hold output.
    pub fn set_hold(&mut self, hold: bool) -> Result<()> {
        self.lease.ensure()?;
        check(unsafe { sys::tg_power_hold(hold) }, "Power hold")
    }

    /// Release `GPIO18` LOW to cut supercapacitor boost once emergency flush is done.
    pub fn shutdown(&mut self) -> Result<()> {
        self.lease.ensure()?;
        unsafe { sys::tg_power_shutdown() };
        Ok(())
    }
}
