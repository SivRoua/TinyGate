//! Single-owner guard and C error mapping shared by every driver facade.
//!
//! Each C component may have exactly one Rust owner for a firmware run. The
//! atomic CAS in [`Lease::acquire`] enforces that; the owning-task structure
//! enforces the components' single-caller serialization contract. Thread
//! affinity is deliberately not encoded here: embassy services hold drivers
//! across `await` (DESIGN.md, 2026-11-21), and one owner is the real boundary.
use anyhow::{Result, bail};
use esp_idf_svc::sys;
use std::sync::atomic::{AtomicBool, Ordering};

/// Map a C `esp_err_t` to a Rust error with a stable operation label.
pub(crate) fn check(code: sys::esp_err_t, operation: &str) -> Result<()> {
    if code != sys::ESP_OK {
        bail!("{operation}: ESP error 0x{code:X}");
    }
    Ok(())
}

/// Ownership of one C component. The lease is only released when the C side is
/// known to be clean: a failed shutdown or an unclean init cleanup keeps it so
/// a second owner cannot initialize a partially released subsystem.
pub(crate) struct Lease {
    owned: &'static AtomicBool,
    name: &'static str,
    active: bool,
}

impl Lease {
    pub(crate) fn acquire(owned: &'static AtomicBool, name: &'static str) -> Result<Self> {
        if owned
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            bail!("{name} already owned");
        }
        Ok(Self {
            owned,
            name,
            active: true,
        })
    }

    pub(crate) fn ensure(&self) -> Result<()> {
        if !self.active {
            bail!("{} already shut down", self.name);
        }
        Ok(())
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    pub(crate) fn release(&mut self) {
        self.active = false;
        self.owned.store(false, Ordering::Release);
    }

    /// Release after a failed C `init` whose cleanup ran as an explicit
    /// `deinit`. `ESP_OK` and `ESP_ERR_INVALID_STATE` both mean the component
    /// holds no live handle, so a later probe may retry. Any other result keeps
    /// the lease: a half-released C subsystem must not get a second owner.
    pub(crate) fn release_if_clean(mut self, cleanup: sys::esp_err_t) {
        if cleanup == sys::ESP_OK || cleanup == sys::ESP_ERR_INVALID_STATE {
            self.release();
        }
    }
}

/// Implement `Drop` for a driver whose `shutdown` is the clean-release path.
/// Keeping the body here gives every owned driver the same release-failure log.
macro_rules! impl_driver_drop {
    ($type:ty) => {
        impl ::core::ops::Drop for $type {
            fn drop(&mut self) {
                if self.lease.is_active()
                    && let Err(err) = self.shutdown()
                {
                    ::log::error!("{err:#}");
                }
            }
        }
    };
}
pub(crate) use impl_driver_drop;
