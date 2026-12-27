//! SPI2 TF card facade (`components/tg_sdcard`).
//!
//! One service task owns the mounted [`SdCard`] for its lifetime and must close
//! all open files under [`SdCard::path`] before dropping or unmounting.
use crate::drivers::lease::{Lease, check, impl_driver_drop};
use anyhow::Result;
use esp_idf_svc::sys;
use std::sync::atomic::AtomicBool;

static OWNED: AtomicBool = AtomicBool::new(false);

pub const MOUNT_PATH: &str = "/sdcard";

/// Typed copy of `tg_sdcard_info_t`; the C ABI stays inside this facade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardInfo {
    pub capacity_bytes: u64,
    pub sector_size_bytes: u32,
    pub clock_khz: u32,
}

pub struct SdCard {
    lease: Lease,
    info: CardInfo,
}

impl SdCard {
    /// Initialize SPI2 and mount an existing FAT16/FAT32 volume at `/sdcard`.
    /// Never formats the card. On failure, runs `tg_sdcard_deinit()` and only
    /// releases the lease when cleanup reports a clean state.
    pub fn mount() -> Result<Self> {
        let lease = Lease::acquire(&OWNED, "SdCard")?;
        // SAFETY: `Lease::acquire` guarantees single-owner initialization of tg_sdcard.
        let init_err = unsafe { sys::tg_sdcard_init() };
        if let Err(err) = check(init_err, "SdCard mount") {
            let cleanup = unsafe { sys::tg_sdcard_deinit() };
            lease.release_if_clean(cleanup);
            return Err(err);
        }

        // SAFETY: `tg_sdcard_info_t` is plain integer POD; C populates all fields on ESP_OK.
        let mut raw: sys::tg_sdcard_info_t = unsafe { std::mem::zeroed() };
        let info_err = unsafe { sys::tg_sdcard_get_info(&mut raw) };
        if let Err(err) = check(info_err, "SdCard info") {
            let cleanup = unsafe { sys::tg_sdcard_deinit() };
            lease.release_if_clean(cleanup);
            return Err(err);
        }

        Ok(Self {
            lease,
            info: CardInfo {
                capacity_bytes: raw.capacity_bytes,
                sector_size_bytes: raw.sector_size_bytes,
                clock_khz: raw.clock_khz,
            },
        })
    }

    pub fn info(&self) -> CardInfo {
        self.info
    }

    pub fn path(&self) -> &'static str {
        MOUNT_PATH
    }

    pub fn is_mounted(&self) -> bool {
        self.lease.is_active() && unsafe { sys::tg_sdcard_is_mounted() }
    }

    /// Unmount `/sdcard` and release SPI2. Callers must close all files on
    /// `/sdcard` first. If unmount fails, the lease is kept so another owner
    /// cannot initialize a half-released driver.
    pub fn shutdown(&mut self) -> Result<()> {
        self.lease.ensure()?;
        // SAFETY: owned exclusively by this instance; caller closed open files.
        check(unsafe { sys::tg_sdcard_deinit() }, "SdCard unmount")?;
        self.lease.release();
        Ok(())
    }

    pub fn unmount(mut self) -> Result<()> {
        self.shutdown()
    }
}

impl_driver_drop!(SdCard);
