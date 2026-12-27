//! Local edge automation engine (M4): TOML subset parser + deterministic TCA state machine.
pub mod engine;
pub mod model;
pub mod parser;

pub use engine::RuleEngine;
pub use model::{
    CompareOp, DEFAULT_COOLDOWN_S, FiredAction, MAX_RULES, MAX_RULES_BYTES, ParseError, Rule,
    RuleSet, RuleStatus, RULE_COMMAND_TIMEOUT_MS, Threshold, TriggerDevice,
};
pub use parser::parse_rules;
