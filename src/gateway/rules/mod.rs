//! Local edge automation engine (M4): compiled `.tgc` container, condition VM
//! and deterministic TCA state machine.
//!
//! `.tgs` source is compiled to `.tgc` by the cloud backend
//! (`TinyGate-Server/backend/rules`); the gateway only validates and executes
//! `.tgc` artifacts.
pub mod engine;
pub mod model;
pub mod tgc;
pub mod vm;

pub use engine::RuleEngine;
pub use model::{
    CompareOp, DEFAULT_COOLDOWN_S, FiredAction, MAX_RULES, Rule, RuleSet, RuleStatus,
    RULE_COMMAND_TIMEOUT_MS, TriggerDevice,
};
