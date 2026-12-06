//! Chip-level system information (wraps tg_system).
use crate::drivers::lease::check;
use anyhow::Result;
use esp_idf_svc::sys;

/// Typed copy of `tg_system_info_t`; the C ABI stays inside this facade.
#[derive(Clone, Copy, Debug)]
pub struct SystemInfo {
    /// `esp_chip_model_t` value.
    pub chip_model: i32,
    pub revision: u16,
    pub cores: u8,
    /// `esp_reset_reason_t` value.
    pub reset_reason: i32,
    pub uptime_ms: u64,
    pub free_heap_bytes: u32,
    pub minimum_free_heap_bytes: u32,
    pub largest_free_block_bytes: u32,
}

pub fn system_info() -> Result<SystemInfo> {
    // SAFETY: `tg_system_info_t` is plain integer/array POD, so zeroes are a
    // valid value. C fills every field before returning ESP_OK, and the struct
    // is only read afterwards on that path.
    let mut info: sys::tg_system_info_t = unsafe { std::mem::zeroed() };
    check(unsafe { sys::tg_system_get_info(&mut info) }, "system info")?;
    Ok(SystemInfo {
        chip_model: info.chip_model,
        revision: info.revision,
        cores: info.cores,
        reset_reason: info.reset_reason,
        uptime_ms: info.uptime_ms,
        free_heap_bytes: info.free_heap_bytes,
        minimum_free_heap_bytes: info.minimum_free_heap_bytes,
        largest_free_block_bytes: info.largest_free_block_bytes,
    })
}
