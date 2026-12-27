//! Board3 U4 green status LED (`tg_board_led`, GPIO6, active-low).
//!
//! Single-owner Rust facade over `components/tg_board_led`. The C archive is
//! built and linked as part of `components/`; this module binds directly to the
//! public ABI declared in `components/tg_board_led/include/tg_board_led.h`.
use crate::drivers::lease::{Lease, check};
use anyhow::Result;
use esp_idf_svc::sys::esp_err_t;
use std::sync::atomic::AtomicBool;

unsafe extern "C" {
    fn tg_board_led_init() -> esp_err_t;
    fn tg_board_led_set(on: bool) -> esp_err_t;
    fn tg_board_led_is_on(on: *mut bool) -> esp_err_t;
    fn tg_board_led_deinit() -> esp_err_t;
}

static OWNED: AtomicBool = AtomicBool::new(false);

pub struct BoardLed {
    lease: Lease,
    on: bool,
}

impl BoardLed {
    /// Initialize GPIO6 with the active-low green LED turned off.
    pub fn new() -> Result<Self> {
        let mut lease = Lease::acquire(&OWNED, "BoardLed")?;
        // SAFETY: `Lease` enforces single initialization and exclusive access.
        if let Err(err) = check(unsafe { tg_board_led_init() }, "BoardLed init") {
            lease.release();
            return Err(err);
        }
        Ok(Self { lease, on: false })
    }

    pub fn set(&mut self, on: bool) -> Result<()> {
        self.lease.ensure()?;
        if self.on == on {
            return Ok(());
        }
        // SAFETY: Initialized and exclusively owned by `self`.
        check(unsafe { tg_board_led_set(on) }, "BoardLed set")?;
        self.on = on;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn is_on(&self) -> Result<bool> {
        self.lease.ensure()?;
        let mut on = false;
        // SAFETY: Valid writable pointer; initialized and owned by `self`.
        check(unsafe { tg_board_led_is_on(&mut on) }, "BoardLed is_on")?;
        Ok(on)
    }
}

impl Drop for BoardLed {
    fn drop(&mut self) {
        if self.lease.is_active() {
            // SAFETY: Owned by `self`; retain ownership if deinit fails.
            let ok = unsafe { tg_board_led_deinit() } == 0;
            if ok {
                self.lease.release();
            }
        }
    }
}
