//! Local TCA (Trigger-Condition-Action) automation rule data model.
use super::vm::Program;
use crate::gateway::command::Action;
use crate::gateway::model::DeviceId;
use std::fmt;

/// Hard bounds for ESP32-C6 memory predictability.
pub const MAX_RULES: usize = 16;
pub const MAX_TRACKED_PROPS: usize = 32;
pub const DEFAULT_COOLDOWN_S: u32 = 30;
pub const RULE_COMMAND_TIMEOUT_MS: u64 = 5_000;
pub const SUPPORTED_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerDevice {
    Any,
    Exact(DeviceId),
}

impl TriggerDevice {
    pub fn matches(self, device: DeviceId) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(expected) => expected == device,
        }
    }
}

impl fmt::Display for TriggerDevice {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => out.write_str("*"),
            Self::Exact(device) => write!(out, "{device}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

impl CompareOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
            Self::Eq => "eq",
            Self::Ne => "ne",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub id: String,
    pub enabled: bool,
    /// Source text of the `when` clause, for status/debug views.
    pub expression: String,
    /// Bytecode that evaluates the `when` expression.
    pub trigger: Program,
    /// Bytecode that re-arms the rule (negated condition or hysteresis band).
    pub rearm: Program,
    pub cooldown_s: u32,
    pub action_device: DeviceId,
    pub action_endpoint: u8,
    pub action: Action,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuleSet {
    pub version: u32,
    pub rules: Vec<Rule>,
}

/// One concrete command emitted by [`super::RuleEngine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FiredAction {
    pub rule_id: String,
    pub device: DeviceId,
    pub endpoint: u8,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RuleStatus {
    pub id: String,
    pub enabled: bool,
    pub expression: String,
    pub action_device: String,
    pub action_endpoint: u8,
    pub action_name: &'static str,
    pub armed: bool,
    pub fire_count: u32,
}
