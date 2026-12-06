//! Chip-level services: no board wiring, no protocol stack.
pub mod system;

pub use system::{SystemInfo, system_info};
