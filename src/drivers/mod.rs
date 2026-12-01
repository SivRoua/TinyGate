//! Hardware adapters: thin, typed facades over the `tg_*` C components.
//!
//! Only adapters the product mainline uses live here. Wi-Fi/BLE/SD/power
//! wrappers return with their milestones instead of being pre-built empty.
pub mod board;
pub mod radio;
pub mod sys;

pub(crate) mod lease;
