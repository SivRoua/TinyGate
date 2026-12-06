//! GPIO8 addressable RGB indicator.
use crate::drivers::lease::{Lease, check, impl_driver_drop};
use anyhow::Result;
use esp_idf_svc::sys;
use std::sync::atomic::AtomicBool;

static OWNED: AtomicBool = AtomicBool::new(false);

pub struct Rgb {
    lease: Lease,
}

impl Rgb {
    pub fn new() -> Result<Self> {
        let lease = Lease::acquire(&OWNED, "RGB")?;
        if let Err(err) = check(unsafe { sys::tg_rgb_init() }, "RGB init") {
            // C leaves cleanup to `tg_rgb_deinit`; keep the lease unless it can
            // confirm the channel and encoder are gone.
            lease.release_if_clean(unsafe { sys::tg_rgb_deinit() });
            return Err(err);
        }
        Ok(Self { lease })
    }

    pub fn set(&mut self, r: u8, g: u8, b: u8, brightness: u8) -> Result<()> {
        self.lease.ensure()?;
        check(unsafe { sys::tg_rgb_set(r, g, b, brightness) }, "RGB set")
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.lease.ensure()?;
        check(unsafe { sys::tg_rgb_deinit() }, "RGB deinit")?;
        self.lease.release();
        Ok(())
    }
}

impl_driver_drop!(Rgb);
